//! Everything that exists while the window is open: GPU, audio, visualizers,
//! UI and settings, plus the per-frame loop.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use winit::{
    dpi::{LogicalSize, PhysicalSize},
    event_loop::ActiveEventLoop,
    monitor::MonitorHandle,
    window::{Fullscreen, Window, WindowId, WindowLevel},
};

use super::{
    awake::Awake,
    capture::FrameCapture,
    cursor::CursorHider,
    fade::SilenceFade,
    frame_stats::{FrameStats, FrameTiming},
    layout::{self, Rect},
};

use crate::{
    audio::{
        self, Capture, DeviceInfo,
        analysis::{Analyzer, AudioFrame, GAIN_LIMIT_DB, GAIN_STEP_DB},
        bands::BandSettings,
        loudest::{self, Readout},
    },
    config::{self, Settings},
    input::Action,
    render::{
        compositor::{Compositor, INCOMING, OUTGOING, PostFx},
        debug_view::DebugView,
        gpu::{Display, Gpu},
        present::{Canvas, Slice, WHOLE},
    },
    ui::{
        Toast, Ui,
        debug_hud::{DebugLabels, describe_peak, hz_long},
        fps_hud::{FpsDetail, FpsHud},
        overlay::{self, Hud, PanelInfo},
    },
    viz::{AutoSwitch, Lineup, Rng, Switcher, Visualizer},
};

const WINDOW_TITLE: &str = "neoViz";
/// Size of the window when not full screen.
pub const WINDOWED_SIZE: LogicalSize<f64> = LogicalSize::new(1280.0, 720.0);
/// Longest frame time fed to the analysis, in seconds.
const MAX_FRAME_DT: f32 = 0.1;
/// How often changed settings are written to disk.
const SAVE_INTERVAL_SECS: f32 = 1.0;

/// What the event loop should do after an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Continue,
    Quit,
}

pub struct Session {
    gpu: Gpu,
    /// Windows the frame is shown in. `displays[0]` is the main window (with
    /// the overlay); span mode adds one per extra monitor.
    displays: Vec<Display>,
    /// The part of the canvas each display shows (same order as `displays`).
    slices: Vec<Slice>,
    spanning: bool,
    /// Every frame is rendered here, then copied to the displays.
    canvas: Canvas,
    capture: Capture,
    analyzer: Analyzer,
    visualizers: Vec<Box<dyn Visualizer>>,
    names: Vec<String>,
    switcher: Switcher,
    auto_switch: AutoSwitch,
    rng: Rng,
    compositor: Compositor,
    debug_view: DebugView,
    ui: Ui,
    settings: Settings,
    /// What's on disk, to know when to save.
    saved: Settings,
    config_path: Option<PathBuf>,
    /// (visualizer, reason) for visualizers that couldn't start, shown in the overlay.
    startup_failures: Vec<(String, String)>,
    since_save: f32,
    devices: Vec<DeviceInfo>,
    device_list_error: Option<String>,
    show_debug: bool,
    show_settings: bool,
    locked: bool,
    toast: Option<Toast>,
    awake: Awake,
    fade: SilenceFade,
    cursor: CursorHider,
    frame_stats: FrameStats,
    /// The loudest frequency, for the debug readouts.
    loudest: Readout,
    /// Saves a frame and quits, when asked to by the environment (dev aid).
    frame_capture: Option<FrameCapture>,
    last_frame: Instant,
}

impl Session {
    pub fn new(
        gpu: Gpu,
        main: Display,
        lineup: Lineup,
        start: usize,
        settings: Settings,
        saved: Settings,
        config_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let size = main.size();
        let Lineup {
            mut visualizers,
            failures: startup_failures,
        } = lineup;
        for v in &mut visualizers {
            v.configure(&settings, true);
        }
        let names: Vec<String> = visualizers.iter().map(|v| v.name().to_owned()).collect();
        let session = Self {
            capture: Capture::start(settings.device.clone())?,
            compositor: Compositor::new(gpu.device(), gpu.surface_format(), size),
            debug_view: DebugView::new(gpu.device(), gpu.surface_format()),
            ui: Ui::new(&main.window, gpu.device(), gpu.ui_format()),
            canvas: Canvas::new(gpu.device(), gpu.surface_format(), size),
            switcher: Switcher::new(visualizers.len(), start),
            toast: Some(Toast::new(names[start].clone())),
            analyzer: Analyzer::default(),
            auto_switch: AutoSwitch::default(),
            rng: Rng::new(seed_from_clock()),
            visualizers,
            names,
            startup_failures,
            settings,
            saved,
            config_path,
            since_save: 0.0,
            devices: Vec::new(),
            device_list_error: None,
            show_debug: false,
            show_settings: false,
            locked: false,
            awake: Awake::default(),
            fade: SilenceFade::default(),
            cursor: CursorHider::default(),
            frame_stats: FrameStats::default(),
            loudest: Readout::default(),
            frame_capture: FrameCapture::from_env(),
            last_frame: Instant::now(),
            displays: vec![main],
            slices: vec![WHOLE],
            spanning: false,
            gpu,
        };
        session.update_title();
        session.window().request_redraw();
        Ok(session)
    }

    /// The main window (the one with the overlay).
    pub fn window(&self) -> &Arc<Window> {
        &self.displays[0].window
    }

    /// Whether `id` is one of this session's windows.
    pub fn owns(&self, id: WindowId) -> bool {
        self.displays.iter().any(|d| d.window.id() == id)
    }

    pub fn is_main(&self, id: WindowId) -> bool {
        self.window().id() == id
    }

    pub fn is_spanning(&self) -> bool {
        self.spanning
    }

    /// Lets the UI see a main-window event first. Returns true if it used it.
    pub fn ui_event(&mut self, event: &winit::event::WindowEvent) -> bool {
        let window = self.displays[0].window.clone();
        self.ui.on_window_event(&window, event)
    }

    /// Hands the main window to the OS to move with the mouse, as if its
    /// title bar were being dragged. Does nothing in full screen or span mode.
    pub fn start_window_move(&self) {
        let window = self.window();
        if self.spanning || window.fullscreen().is_some() {
            return;
        }
        if let Err(e) = window.drag_window() {
            log::warn!("couldn't move the window: {e}");
        }
    }

    pub fn ui_wants_keyboard(&self) -> bool {
        self.ui.wants_keyboard()
    }

    /// A window changed size. Outside span mode the canvas follows the main window.
    pub fn on_resized(&mut self, id: WindowId, size: PhysicalSize<u32>) {
        let Some(display) = self.displays.iter_mut().find(|d| d.window.id() == id) else {
            return;
        };
        display.resize(&self.gpu, size);
        if !self.spanning && self.is_main(id) {
            let size = self.displays[0].size();
            self.resize_canvas(size);
        }
    }

    fn resize_canvas(&mut self, size: (u32, u32)) {
        let device = self.gpu.device();
        self.canvas.resize(device, size);
        self.compositor.resize(device, size);
        for v in &mut self.visualizers {
            v.resize(device, size);
        }
    }

    /// Spreads one canvas over every monitor, with a full-screen window on each.
    pub fn enter_span(&mut self, event_loop: &ActiveEventLoop) {
        if self.spanning {
            return;
        }
        let main = self.window().clone();
        let monitors: Vec<MonitorHandle> = main.available_monitors().collect();
        let here = main.current_monitor().or_else(|| monitors.first().cloned());
        if monitors.len() < 2 {
            main.set_fullscreen(Some(Fullscreen::Borderless(here)));
            self.toast = Some(Toast::new("Only one monitor found: full screen instead"));
            return;
        }
        // The main window (with the overlay) stays on the monitor it's on.
        let mut ordered: Vec<MonitorHandle> = here.iter().cloned().collect();
        ordered.extend(monitors.into_iter().filter(|m| Some(m) != here.as_ref()));
        main.set_fullscreen(Some(Fullscreen::Borderless(ordered.first().cloned())));
        for monitor in &ordered[1..] {
            match self.open_span_window(event_loop, monitor) {
                Ok(display) => self.displays.push(display),
                Err(e) => {
                    log::error!("span mode: {e:#}");
                    self.leave_span();
                    self.toast = Some(Toast::new("Couldn't open a window on every monitor"));
                    return;
                }
            }
        }
        let rects: Vec<Rect> = ordered.iter().map(monitor_rect).collect();
        let layout = layout::span(&rects);
        log::info!(
            "spanning {} monitors, canvas {}x{}",
            rects.len(),
            layout.canvas.0,
            layout.canvas.1
        );
        self.slices = layout
            .slices
            .iter()
            .map(|r| r.uv_in(layout.canvas))
            .collect();
        self.spanning = true;
        self.resize_canvas(layout.canvas);
        self.toast = Some(Toast::new(format!("Spanning {} monitors", rects.len())));
    }

    fn open_span_window(
        &self,
        event_loop: &ActiveEventLoop,
        monitor: &MonitorHandle,
    ) -> Result<Display> {
        let attrs = super::icon::apply(Window::default_attributes())
            .with_title(WINDOW_TITLE)
            .with_decorations(false)
            .with_position(monitor.position())
            .with_inner_size(monitor.size())
            .with_fullscreen(Some(Fullscreen::Borderless(Some(monitor.clone()))));
        let window = event_loop
            .create_window(attrs)
            .context("creating a window for another monitor")?;
        // Match the other windows if the cursor is hidden right now.
        window.set_cursor_visible(self.cursor.visible());
        self.gpu.add_display(Arc::new(window))
    }

    /// Back to one window, windowed.
    ///
    /// The original main window always stays, so it returns to its own
    /// monitor and size. (On KDE Wayland focus may stay on the other monitor:
    /// see the README's span mode notes.)
    pub fn leave_span(&mut self) {
        // Dropping the extra displays closes their windows.
        self.displays.truncate(1);
        self.slices = vec![WHOLE];
        self.spanning = false;
        self.window().set_fullscreen(None);
        let size = self.displays[0].size();
        self.resize_canvas(size);
    }

    pub fn cursor_moved(&mut self) {
        self.cursor.moved();
    }

    /// Hides the cursor over our windows once it's been still in full screen
    /// or span mode (see [`CursorHider`]).
    fn update_cursor(&mut self, dt: f32) {
        let immersive = self.spanning || self.window().fullscreen().is_some();
        if let Some(visible) = self.cursor.update(dt, immersive, self.show_settings) {
            for display in &self.displays {
                display.window.set_cursor_visible(visible);
            }
        }
    }

    pub fn apply(&mut self, action: Action, event_loop: &ActiveEventLoop) -> Outcome {
        match action {
            Action::SensitivityUp | Action::SensitivityDown => {
                let step = if action == Action::SensitivityUp {
                    GAIN_STEP_DB
                } else {
                    -GAIN_STEP_DB
                };
                let gain =
                    (self.settings.sensitivity_db + step).clamp(-GAIN_LIMIT_DB, GAIN_LIMIT_DB);
                self.settings.sensitivity_db = gain;
                self.toast = Some(Toast::new(format!("Sensitivity {gain:+} dB")));
            }
            Action::ResetSensitivity => {
                self.settings.sensitivity_db = 0.0;
                self.toast = Some(Toast::new("Sensitivity +0 dB".to_owned()));
            }
            Action::NextVisualizer | Action::PreviousVisualizer => {
                let direction = if action == Action::NextVisualizer {
                    1
                } else {
                    -1
                };
                self.switcher.step(direction, &self.rotation());
                self.on_switched();
            }
            Action::ToggleRandom => {
                self.settings.random_mode = !self.settings.random_mode;
                self.auto_switch.reset();
                self.toast = Some(Toast::new(format!(
                    "Random mode {}",
                    on_off(self.settings.random_mode)
                )));
            }
            Action::ToggleLock => self.toggle_lock(),
            Action::NextPreset | Action::PreviousPreset => {
                let direction = if action == Action::NextPreset { 1 } else { -1 };
                let current = &mut self.visualizers[self.switcher.current()];
                if let Some(preset) = current.step_preset(direction) {
                    self.toast = Some(Toast::new(format!("{}: {preset}", current.name())));
                }
            }
            Action::ToggleSettings => self.set_settings_open(!self.show_settings),
            Action::ToggleDebugView => self.show_debug = !self.show_debug,
            Action::ToggleBloom => {
                self.settings.bloom = !self.settings.bloom;
                self.toast = Some(Toast::new(format!("Bloom {}", on_off(self.settings.bloom))));
            }
            Action::ToggleScanlines => {
                self.settings.scanlines = !self.settings.scanlines;
                self.toast = Some(Toast::new(format!(
                    "Scanlines {}",
                    on_off(self.settings.scanlines)
                )));
            }
            Action::ToggleFullscreen if self.spanning => self.leave_span(),
            Action::ToggleFullscreen => {
                let window = self.window();
                let next = match window.fullscreen() {
                    Some(_) => None,
                    None => Some(Fullscreen::Borderless(window.current_monitor())),
                };
                window.set_fullscreen(next);
            }
            Action::EnterSpan => self.enter_span(event_loop),
            Action::Escape if self.show_settings => self.set_settings_open(false),
            Action::Escape if self.spanning => self.leave_span(),
            Action::Escape if self.window().fullscreen().is_some() => {
                self.window().set_fullscreen(None)
            }
            Action::Escape => return Outcome::Quit,
        }
        Outcome::Continue
    }

    pub fn redraw(&mut self) {
        let now = Instant::now();
        // Clamp so a stall (e.g. dragging the window) doesn't cause a huge jump.
        let dt = (now - self.last_frame).as_secs_f32().min(MAX_FRAME_DT);
        self.last_frame = now;

        self.analyzer.settings = BandSettings {
            gain_db: self.settings.sensitivity_db,
            decay_secs: self.settings.smoothing_secs,
        };
        let sample_rate = self.capture.sample_rate();
        self.analyzer.ingest(&mut self.capture.consumer);
        self.analyzer.analyze(sample_rate, dt);
        let (beat, silent) = {
            let audio = self.analyzer.frame();
            let peak = loudest::loudest(audio.spectrum_db, sample_rate);
            self.loudest.update(peak, dt);
            (audio.beat.then_some(audio.beat_intensity), audio.silent)
        };
        self.awake.update(self.settings.keep_awake, silent, dt);
        self.fade.update(self.settings.fade_on_silence, silent, dt);
        self.update_cursor(dt);
        if self.settings.random_mode
            && !self.locked
            && self.auto_switch.tick(
                dt,
                self.settings.auto_switch_secs,
                self.settings.switch_on_beat,
                beat,
            )
        {
            self.switcher.random(&self.rotation(), &mut self.rng);
            self.on_switched();
        }
        if let Some(message) = self.visualizers[self.switcher.current()].take_message() {
            self.toast = Some(Toast::new(message));
        }
        if let Some(toast) = &mut self.toast
            && !toast.tick(dt)
        {
            self.toast = None;
        }

        self.build_ui();

        let audio = self.analyzer.frame();
        let size = self.canvas.size();
        // Visualizers see a scaled clock (Speed) and softened beats (Beat
        // flashes); analysis, crossfades and the UI keep real time.
        let motion_dt = dt * self.settings.speed;
        let calmed = AudioFrame {
            beat_intensity: audio.beat_intensity * self.settings.flash,
            ..audio
        };
        if self.show_debug {
            let scale = self.window().scale_factor() as f32;
            self.debug_view
                .update(self.gpu.queue(), &audio, sample_rate, size, scale, dt);
        } else {
            self.switcher.advance(dt);
            let current = self.switcher.current();
            for index in std::iter::once(current).chain(self.switcher.outgoing()) {
                self.visualizers[index].update(&calmed, motion_dt);
            }
        }
        let wait = self.draw(size);
        if let Some(capture) = &mut self.frame_capture
            && capture.due(dt)
        {
            if let Err(e) = capture.save(self.gpu.device(), self.gpu.queue(), self.canvas.view()) {
                log::error!("couldn't save the frame: {e:#}");
            }
            std::process::exit(0);
        }
        self.save_if_changed(dt);
        let total = now.elapsed().as_secs_f32();
        self.frame_stats.record(FrameTiming {
            dt,
            work: (total - wait).max(0.0),
            wait,
        });
        self.window().request_redraw();
    }

    /// Renders the frame into the canvas, then copies each display its slice.
    /// Returns the seconds spent blocked on the displays (acquire + present).
    fn draw(&mut self, size: (u32, u32)) -> f32 {
        let current = self.switcher.current();
        let mix = self.switcher.mix();
        let post = PostFx {
            bloom: self.settings.bloom,
            scanlines: self.settings.scanlines,
        };
        let (device, queue) = (self.gpu.device(), self.gpu.queue());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame"),
        });

        let canvas = self.canvas.view();
        if self.show_debug {
            self.debug_view.draw(&mut encoder, canvas);
        } else {
            if let Some(index) = self.switcher.outgoing() {
                self.visualizers[index].render(
                    queue,
                    &mut encoder,
                    self.compositor.slot(OUTGOING),
                    size,
                );
            }
            self.visualizers[current].render(
                queue,
                &mut encoder,
                self.compositor.slot(INCOMING),
                size,
            );
            let brightness = self.fade.brightness();
            self.compositor
                .draw(queue, &mut encoder, canvas, mix, post, brightness);
        }

        let mut wait = Duration::ZERO;
        let mut frames = Vec::with_capacity(self.displays.len());
        for (i, display) in self.displays.iter_mut().enumerate() {
            let started = Instant::now();
            let frame = display.acquire(&self.gpu);
            wait += started.elapsed();
            if let Some(frame) = &frame {
                let slice = self.slices.get(i).copied().unwrap_or(WHOLE);
                self.canvas
                    .present(device, queue, &mut encoder, i, slice, &frame.view());
                if i == 0 {
                    let ui_view = frame.ui_view(&self.gpu);
                    self.ui
                        .paint(device, queue, &mut encoder, &ui_view, display.size());
                }
            }
            frames.push(frame);
        }
        queue.submit([encoder.finish()]);
        let started = Instant::now();
        for (display, frame) in self.displays.iter_mut().zip(frames) {
            if let Some(frame) = frame {
                display.present(&self.gpu, frame);
            }
        }
        wait += started.elapsed();
        wait.as_secs_f32()
    }

    /// What's on screen, e.g. "Bars & Peaks" or "MilkDrop: preset name".
    fn showing(&self) -> String {
        if self.show_debug {
            return "Analysis debug view".to_owned();
        }
        let current = self.switcher.current();
        let name = &self.names[current];
        match self.visualizers[current].showing() {
            Some(item) => format!("{name}: {item}"),
            None => name.clone(),
        }
    }

    /// The audio line of the detailed FPS readout.
    fn audio_summary(&self) -> String {
        let rate = hz_long(self.capture.sample_rate() as f32);
        match self.loudest.shown() {
            Some(peak) => format!("{rate} audio · loudest {}", describe_peak(peak)),
            None => format!("{rate} audio · quiet"),
        }
    }

    /// Lays out the overlay and HUD, then acts on anything the user changed.
    fn build_ui(&mut self) {
        let before = self.settings.clone();
        let capture_error = self.capture.error();
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        let info = PanelInfo {
            visualizers: &names,
            current: self.switcher.current(),
            devices: &self.devices,
            device_list_error: self.device_list_error.as_deref(),
            capture_error: capture_error.as_deref(),
            locked: self.locked,
            config_path: self.config_path.as_deref(),
            statuses: self
                .startup_failures
                .iter()
                .cloned()
                .chain(
                    self.visualizers
                        .iter()
                        .filter_map(|v| v.status().map(|s| (v.name().to_owned(), s))),
                )
                .collect(),
            keeping_awake: self.awake.is_holding(),
        };
        let credit = (!self.show_debug)
            .then(|| self.visualizers[self.switcher.current()].credit())
            .flatten()
            .map(str::to_owned);
        let hud = Hud {
            toast: self.toast.as_ref(),
            fps: self.settings.show_fps.then(|| FpsHud {
                fps: self.frame_stats.fps(),
                detail: self.settings.fps_detail.then(|| FpsDetail {
                    showing: self.showing(),
                    figures: *self.frame_stats.detail(),
                    recent_ms: self.frame_stats.recent_ms(),
                    audio: self.audio_summary(),
                }),
            }),
            // Span mode splits the canvas across windows; the labels only
            // fit the whole-canvas layout of a single window.
            debug: (self.show_debug && !self.spanning).then(|| DebugLabels {
                sample_rate: self.capture.sample_rate(),
                band_edges: self.analyzer.frame().bands.edges().to_vec(),
                loudest: self.loudest.shown(),
            }),
            capture_error: capture_error.as_deref(),
            credit: credit.as_deref(),
        };
        let mut requests = Default::default();
        let mut open = self.show_settings;
        let settings = &mut self.settings;
        let window = self.displays[0].window.clone();
        self.ui.run(&window, |ctx| {
            if open {
                requests = overlay::settings_panel(ctx, settings, &info, &mut open);
            }
            overlay::draw_hud(ctx, &hud);
        });
        self.show_settings = open;

        if let Some(index) = requests.select {
            self.switcher.select(index);
            self.on_switched();
        }
        if requests.refresh_devices {
            self.refresh_devices();
        }
        if requests.toggle_lock {
            self.toggle_lock();
        }
        self.apply_changes(&before);
        if self.settings != before || requests.rescan_presets {
            for v in &mut self.visualizers {
                v.configure(&self.settings, requests.rescan_presets);
            }
        }
    }

    /// Applies settings that need more than being read each frame.
    fn apply_changes(&mut self, before: &Settings) {
        let s = &self.settings;
        if s.device != before.device {
            match Capture::start(s.device.clone()) {
                Ok(capture) => {
                    self.capture = capture;
                    let label = s.device.as_deref().unwrap_or("default output");
                    log::info!("capture device: {label}");
                }
                Err(e) => log::error!("restarting capture: {e:#}"),
            }
        }
        if s.always_on_top != before.always_on_top || s.borderless != before.borderless {
            self.apply_window_settings();
        }
        if s.random_mode != before.random_mode {
            self.auto_switch.reset();
        }
    }

    pub fn apply_window_settings(&self) {
        self.window()
            .set_window_level(if self.settings.always_on_top {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        self.window().set_decorations(!self.settings.borderless);
    }

    fn set_settings_open(&mut self, open: bool) {
        if open && !self.show_settings {
            self.refresh_devices();
        }
        self.show_settings = open;
    }

    fn toggle_lock(&mut self) {
        self.locked = !self.locked;
        for v in &mut self.visualizers {
            v.set_locked(self.locked);
        }
        let text = if self.locked { "Locked" } else { "Unlocked" };
        self.toast = Some(Toast::new(text));
    }

    fn refresh_devices(&mut self) {
        match audio::list_devices() {
            Ok(devices) => {
                self.devices = devices;
                self.device_list_error = None;
            }
            Err(e) => self.device_list_error = Some(format!("{e:#}")),
        }
    }

    fn rotation(&self) -> Vec<bool> {
        self.names
            .iter()
            .map(|n| self.settings.is_in_rotation(n))
            .collect()
    }

    fn on_switched(&mut self) {
        let name = &self.names[self.switcher.current()];
        self.settings.visualizer = Some(name.clone());
        self.toast = Some(Toast::new(name.clone()));
        self.auto_switch.reset();
        self.show_debug = false;
        self.update_title();
    }

    fn update_title(&self) {
        let name = &self.names[self.switcher.current()];
        self.window().set_title(&format!("{WINDOW_TITLE} · {name}"));
    }

    fn save_if_changed(&mut self, dt: f32) {
        self.since_save += dt;
        if self.since_save >= SAVE_INTERVAL_SECS {
            self.since_save = 0.0;
            self.save();
        }
    }

    /// Writes settings to disk if they changed since the last save.
    pub fn save(&mut self) {
        let Some(path) = &self.config_path else {
            return;
        };
        if self.settings == self.saved {
            return;
        }
        match config::save(&self.settings, path) {
            Ok(()) => self.saved = self.settings.clone(),
            Err(e) => log::warn!("saving settings: {e:#}"),
        }
    }
}

fn monitor_rect(m: &MonitorHandle) -> Rect {
    let (pos, size) = (m.position(), m.size());
    Rect::new(pos.x, pos.y, size.width, size.height)
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn seed_from_clock() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.subsec_nanos() ^ d.as_secs() as u32)
}
