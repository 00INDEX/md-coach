use crate::catalog::CardCatalog;
use crate::coach::{
    codex::{provider::CodexProvider, CustomProvider},
    controller::{Command, Controller, ControllerOptions, GenerationPhase, Stage},
    endpoint::Endpoint,
    openai::{OpenAiProvider, WireApi},
    platform::{self, TrayEvent},
    preferences::{self, AppSettings, ResolvedService, ServiceKind},
    provider::{AgentProvider, ModelOption},
};
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

use crate::ui::{self, diagnostics};

fn project_root() -> Result<PathBuf, String> {
    if let Ok(executable) = std::env::current_exe() {
        for directory in executable
            .parent()
            .into_iter()
            .flat_map(|parent| [Some(parent), parent.parent()])
            .flatten()
        {
            if directory.join("prompts").is_dir() && directory.join("data/cards.json").is_file() {
                return Ok(directory.to_owned());
            }
        }
    }
    std::env::current_dir().map_err(|error| error.to_string())
}

fn find_codex() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            let executable = directory.join("codex.exe");
            if executable.is_file() {
                return executable.canonicalize().ok();
            }
        }
    }
    let directory = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("OpenAI/Codex/bin");
    std::fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("codex.exe"))
        .filter(|path| path.is_file())
        .max_by_key(|path| {
            path.metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
        })
}

struct Options {
    root: PathBuf,
    codex: PathBuf,
    model: Option<String>,
    show_settings: bool,
    control: Option<TrayEvent>,
}
impl Options {
    fn parse() -> Result<Self, String> {
        let mut value = Self {
            root: project_root()?,
            codex: find_codex().unwrap_or_else(|| "codex.exe".into()),
            model: None,
            show_settings: false,
            control: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--settings" {
                value.show_settings = true;
                continue;
            }
            if arg == "--quit" {
                value.control = Some(TrayEvent::Exit);
                continue;
            }
            if arg == "--show-existing" {
                value.control = Some(TrayEvent::Show);
                continue;
            }
            if arg == "--hide-existing" {
                value.control = Some(TrayEvent::Hide);
                continue;
            }
            let next = args.next().ok_or_else(|| format!("缺少参数值：{arg}"))?;
            match arg.as_str() {
                "--root" => value.root = next.into(),
                "--codex" => value.codex = next.into(),
                "--model" => value.model = Some(next),
                _ => return Err(format!("未知参数：{arg}")),
            }
        }
        value.root = std::fs::canonicalize(value.root).map_err(|e| e.to_string())?;
        Ok(value)
    }
}

struct CoachApp {
    controller: Controller,
    tray: Option<platform::TrayHandle>,
    relay: Option<std::thread::JoinHandle<()>>,
    relay_stop: Arc<AtomicBool>,
    quit_signal: Arc<AtomicBool>,
    window_registered: bool,
    input: String,
    submission_pending: Option<(u64, Instant)>,
    pending_draft: Option<String>,
    quitting: bool,
    initial_show: bool,
    frames: u64,
    settings_ui: ui::SettingsUi,
    last_stage: Option<Stage>,
    last_generation_phase: Option<(u64, GenerationPhase)>,
    last_read_error: Option<String>,
    rich_text: ui::rich_text::Renderer,
}

/// The large model's service and, when configured, the small model's own.
struct ModelServices {
    provider: Arc<dyn AgentProvider>,
    models: Vec<ModelOption>,
    fast_provider: Option<Arc<dyn AgentProvider>>,
    fast_models: Vec<ModelOption>,
}

impl CoachApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        options: Options,
        catalog: CardCatalog,
        mut settings: AppSettings,
        services: ModelServices,
        mut catalog_error: Option<String>,
    ) -> Result<Self, String> {
        let ModelServices {
            provider,
            models,
            fast_provider,
            fast_models,
        } = services;
        configure_ui(&cc.egui_ctx);
        let rich_text = ui::rich_text::Renderer::new(&cc.egui_ctx, catalog.clone())?;
        settings.agent.model = options.model.clone().or(settings.agent.model);
        if !models.is_empty() {
            match settings.agent.normalize(&models) {
                Ok(preferences) => settings.agent = preferences,
                Err(_) => catalog_error = Some("当前模型不可用，请重新选择".into()),
            }
        }
        let mut settings_ui =
            ui::SettingsUi::new(settings.agent.clone(), models.clone(), catalog_error);
        settings_ui.open = options.show_settings;
        settings_ui.fast_models = fast_models.clone();
        let window_registered = register_window(cc);
        let (tray_tx, tray_events) = mpsc::channel();
        let tray = platform::spawn_tray(tray_tx)?;
        let ctx = cc.egui_ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        let controller = Controller::start(
            ControllerOptions {
                journal: None,
                root: options.root.clone(),
                provider,
                model: settings.agent.model,
                reasoning_effort: settings.agent.reasoning_effort,
                fast_mode: settings.agent.fast_mode,
                models,
                learning_timeout_seconds: settings.learning_timeout_seconds.clamp(30, 1800),
                answer_timeout_seconds: settings.answer_timeout_seconds.clamp(30, 600),
                quick_reasoning_effort: settings.quick_reasoning_effort.clone(),
                auto_quick_answer: settings.auto_quick_answer,
                guide_max_steps: settings.guide_max_steps,
                fast_provider,
                fast_model: settings.fast_model.clone(),
                fast_models: fast_models.clone(),
            },
            catalog,
            wake,
        );
        let relay_stop = Arc::new(AtomicBool::new(false));
        let relay_end = relay_stop.clone();
        let quit_signal = Arc::new(AtomicBool::new(false));
        let quit = quit_signal.clone();
        let relay_ctx = cc.egui_ctx.clone();
        let command_tx = controller.commands.clone();
        let key = instance_key(&options.root);
        let relay = std::thread::spawn(move || {
            let signals = platform::control_receiver(&key).ok();
            while !relay_end.load(Ordering::Relaxed) {
                let event = signals
                    .as_ref()
                    .and_then(|s| s.poll())
                    .map(|event| (event, "ipc"))
                    .or_else(|| {
                        tray_events
                            .recv_timeout(Duration::from_millis(100))
                            .ok()
                            .map(|event| (event, "tray"))
                    });
                if let Some((event, source)) = event {
                    diagnostics::event(
                        "relay",
                        serde_json::json!({"source":source,"action":format!("{event:?}")}),
                    );
                    match event {
                        TrayEvent::Show => {
                            platform::show_overlay();
                        }
                        TrayEvent::Hide => {
                            platform::hide_overlay();
                        }
                        TrayEvent::Exit => {
                            quit.store(true, Ordering::Relaxed);
                            let _ = command_tx.send(Command::Exit);
                            platform::request_close_overlay();
                            relay_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    relay_ctx.request_repaint();
                }
            }
        });
        Ok(Self {
            controller,
            tray: Some(tray),
            relay: Some(relay),
            relay_stop,
            quit_signal,
            window_registered,
            input: String::new(),
            submission_pending: None,
            pending_draft: None,
            quitting: false,
            initial_show: true,
            frames: 0,
            settings_ui,
            last_stage: None,
            last_generation_phase: None,
            last_read_error: None,
            rich_text,
        })
    }
    fn send(&mut self, action: ui::Action) {
        if self.submission_pending.is_some() {
            return;
        }
        self.submission_pending =
            Some((self.controller.snapshot().requests_started, Instant::now()));
        if !matches!(action, ui::Action::Send) {
            self.pending_draft = None;
            let command = match action {
                ui::Action::QuickAnswer => Command::QuickAnswer,
                ui::Action::Continue => Command::Continue,
                _ => Command::Guide,
            };
            let _ = self.controller.commands.send(command);
        } else if !self.input.trim().is_empty() {
            self.pending_draft = Some(self.input.clone());
            let _ = self
                .controller
                .commands
                .send(Command::Ask(self.input.clone()));
        }
    }
}

impl eframe::App for CoachApp {
    fn auto_save_interval(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn persist_egui_memory(&self) -> bool {
        false // Persist native geometry only, not chat/editor/popup state.
    }

    fn ui(&mut self, root: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = &root.ctx().clone();
        self.frames += 1;
        if !self.window_registered {
            self.window_registered = register_window(frame);
        }
        if self.frames == 1 && !self.initial_show {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        ctx.request_repaint_after(Duration::from_millis(200));
        if self.initial_show {
            self.initial_show = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            platform::show_overlay();
        }
        if self.quit_signal.load(Ordering::Relaxed) {
            if !self.quitting {
                diagnostics::event("quit_signal", serde_json::json!({"frame":self.frames}));
            }
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            diagnostics::event(
                "close_requested_hide",
                serde_json::json!({"frame":self.frames}),
            );
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            platform::hide_overlay();
        }
        let view = self.controller.snapshot();
        if self.last_read_error != view.read_error {
            diagnostics::event(
                "reader_status",
                serde_json::json!({"error":view.read_error}),
            );
            self.last_read_error = view.read_error.clone();
        }
        if self.last_stage != Some(view.stage) {
            diagnostics::event(
                "stage",
                serde_json::json!({"frame":self.frames,"stage":view.stage,
                    "error":if view.stage == Stage::Error {Some(view.status.as_str())} else {None}}),
            );
            self.last_stage = Some(view.stage);
        }
        let generation_phase = view
            .generation
            .as_ref()
            .map(|g| (g.started_at_unix_ms, g.phase));
        if self.last_generation_phase != generation_phase {
            if let Some(generation) = &view.generation {
                diagnostics::event(
                    "generation_phase",
                    serde_json::json!({
                        "started_at_unix_ms":generation.started_at_unix_ms,
                        "phase":generation.phase,
                        "elapsed_ms":crate::timestamp_ms().saturating_sub(generation.started_at_unix_ms)
                    }),
                );
            }
            self.last_generation_phase = generation_phase;
        }
        if let Some((count, sent)) = &self.submission_pending {
            let accepted = view.requests_started > *count;
            if accepted
                || view.stage == Stage::Error
                || view.deck_hash.is_none()
                || sent.elapsed() > Duration::from_secs(2)
            {
                if accepted {
                    if let Some(draft) = &self.pending_draft {
                        if self.input == *draft
                            && view
                                .messages
                                .iter()
                                .rev()
                                .any(|m| m.role == "user" && m.text == draft.trim())
                        {
                            self.input.clear();
                        }
                    }
                }
                self.submission_pending = None;
                self.pending_draft = None;
            }
        }
        let busy = matches!(view.stage, Stage::Learning | Stage::Answering)
            || self.submission_pending.is_some();
        let ready = view.has_memory && !busy;
        let action = ui::draw(
            root,
            &view,
            &mut self.input,
            busy,
            ready,
            &mut self.settings_ui,
            &self.rich_text,
        );
        match action {
            ui::Action::Guide
            | ui::Action::QuickAnswer
            | ui::Action::Continue
            | ui::Action::Send => self.send(action),
            ui::Action::Retry => {
                let _ = self.controller.commands.send(Command::RetryLearning);
            }
            ui::Action::Cancel => {
                let _ = self.controller.commands.send(Command::Cancel);
            }
            ui::Action::Configure(preferences) => {
                if self
                    .controller
                    .commands
                    .send(Command::Configure(preferences))
                    .is_err()
                {
                    self.settings_ui.delivery_failed();
                }
            }
            ui::Action::SetStep(step) => {
                let _ = self.controller.commands.send(Command::SetStep(step));
            }
            ui::Action::Setting(change) => {
                if self
                    .controller
                    .commands
                    .send(Command::Setting(change))
                    .is_err()
                {
                    self.settings_ui.delivery_failed();
                }
            }
            ui::Action::None => {}
        }
    }
}

impl Drop for CoachApp {
    fn drop(&mut self) {
        diagnostics::event(
            "ui_drop",
            serde_json::json!({"quitting":self.quitting,"quit_signal":self.quit_signal.load(Ordering::Relaxed),
            "panicking":std::thread::panicking(),"stage":self.last_stage,"frame":self.frames}),
        );
        self.relay_stop.store(true, Ordering::Relaxed);
        platform::register_overlay_window(0);
        let _ = self.controller.commands.send(Command::Exit);
        self.tray.take();
        if let Some(relay) = self.relay.take() {
            let _ = relay.join();
        }
    }
}

fn register_window(handle: &impl HasWindowHandle) -> bool {
    if let Ok(handle) = handle.window_handle() {
        if let RawWindowHandle::Win32(native) = handle.as_raw() {
            return platform::register_overlay_window(native.hwnd.get() as u64);
        }
    }
    false
}

fn instance_key(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(root.to_string_lossy().to_lowercase())
    )[..20]
        .to_owned()
}

fn configure_ui(ctx: &egui::Context) {
    ctx.set_visuals(egui::Visuals::dark());
    let mut fonts = egui::FontDefinitions::default();
    for path in ui::chinese_font_paths() {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("Chinese".into(), egui::FontData::from_owned(bytes).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "Chinese".into());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("Chinese".into());
            break;
        }
    }
    ctx.set_fonts(fonts);
    ui::configure(ctx);
}

#[cfg(windows)]
struct Instance(*mut std::ffi::c_void);
#[cfg(windows)]
impl Instance {
    fn lock(root: &Path) -> Result<Self, String> {
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateMutexW(
                attributes: *const std::ffi::c_void,
                owner: i32,
                name: *const u16,
            ) -> *mut std::ffi::c_void;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        let name: Vec<u16> = format!("Local\\md-state-coach-{}\0", instance_key(root))
            .encode_utf16()
            .collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if handle.is_null() {
                return Err("无法建立单实例锁".into());
            }
            if GetLastError() == 183 {
                CloseHandle(handle);
                return Err("助手已经在系统托盘运行，请从托盘打开。".into());
            }
            Ok(Self(handle))
        }
    }
}
#[cfg(windows)]
impl Drop for Instance {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Build a configured model service. `model` is the default model of an
/// OpenAI-compatible service; Codex picks models per request.
fn build_service(
    codex: &Path,
    service: &ResolvedService,
    model: Option<String>,
) -> Result<Arc<dyn AgentProvider>, &'static str> {
    let endpoint = service
        .endpoint
        .as_ref()
        .map(|endpoint| {
            Endpoint::new(
                &endpoint.base_url,
                endpoint.key.clone(),
                endpoint
                    .headers
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            )
        })
        .transpose()?;
    Ok(match service.kind {
        ServiceKind::Codex => Arc::new(
            CodexProvider::new(codex.to_owned())
                .with_custom_provider(endpoint.map(CustomProvider::new)),
        ),
        ServiceKind::OpenAi => Arc::new(
            OpenAiProvider::from_endpoint(
                endpoint.ok_or("OpenAI 兼容服务需要填写 base_url。")?,
                model,
            )?
            .with_wire(WireApi::parse(service.api.as_deref())?)
            .with_extra_body(service.extra_body.as_ref())?,
        ),
    })
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut options = Options::parse().map_err(std::io::Error::other)?;
    if let Some(control) = options.control {
        platform::send_control(&instance_key(&options.root), control);
        return Ok(());
    }
    #[cfg(windows)]
    let _instance = match Instance::lock(&options.root) {
        Ok(lock) => lock,
        Err(error) => {
            if platform::send_control(&instance_key(&options.root), TrayEvent::Show) {
                return Ok(());
            }
            return Err(std::io::Error::other(error).into());
        }
    };
    diagnostics::install(&options.root);
    let settings = preferences::load(options.root.join("coach-settings.json"))?;
    let main = settings.main_service();
    if main.kind == ServiceKind::OpenAi {
        // The launcher's `--model` fallback is Codex's default model name and
        // means nothing to another service.
        options.model = None;
    }
    let provider = build_service(&options.codex, &main, settings.agent.model.clone())
        .map_err(std::io::Error::other)?;
    let (models, catalog_error) = match provider.available_models() {
        Ok(models) => (models, None),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    // The small model may live on a different service than the large one,
    // typically a local server next to a hosted large model.
    let fast_provider = settings
        .fast_service()
        .map(|fast| build_service(&options.codex, &fast, settings.fast_model.clone()))
        .transpose()
        .map_err(std::io::Error::other)?;
    let fast_models = match &fast_provider {
        Some(provider) => provider.available_models().unwrap_or_default(),
        None => models.clone(),
    };
    let catalog = CardCatalog::load(options.root.join("data/cards.json"))?;
    let native = eframe::NativeOptions {
        persist_window: true,
        persistence_path: Some(options.root.join("runtime/window.ron")),
        viewport: egui::ViewportBuilder::default()
            .with_title(platform::OVERLAY_TITLE)
            .with_inner_size([380.0, 620.0])
            .with_min_inner_size([320.0, 400.0])
            .with_visible(false)
            .with_active(false)
            .with_taskbar(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let outcome = eframe::run_native(
        platform::OVERLAY_TITLE,
        native,
        Box::new(move |cc| {
            Ok(Box::new(
                CoachApp::new(
                    cc,
                    options,
                    catalog,
                    settings,
                    ModelServices {
                        provider,
                        models,
                        fast_provider,
                        fast_models,
                    },
                    catalog_error,
                )
                .map_err(std::io::Error::other)?,
            ))
        }),
    );
    diagnostics::event(
        "event_loop_returned",
        serde_json::json!({"success":outcome.is_ok()}),
    );
    outcome?;
    Ok(())
}

pub(crate) fn run_application() {
    if let Err(error) = run() {
        let text = error.to_string();
        #[cfg(windows)]
        {
            #[link(name = "user32")]
            extern "system" {
                fn MessageBoxW(
                    window: *mut std::ffi::c_void,
                    text: *const u16,
                    title: *const u16,
                    flags: u32,
                ) -> i32;
            }
            let wide: Vec<u16> = format!("{text}\0").encode_utf16().collect();
            let title: Vec<u16> = "Master Duel 对局助手\0".encode_utf16().collect();
            unsafe {
                MessageBoxW(std::ptr::null_mut(), wide.as_ptr(), title.as_ptr(), 0x10);
            }
        }
        eprintln!("{text}");
        std::process::exit(1);
    }
}
