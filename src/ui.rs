use crate::cursor_motion::{Grid as CursorGrid, Motion as CursorMotion};
use crate::resource_sidebar::{MonitorView, Sidebar};
use crate::theme::{self, ACCENT, BG, CHROME, CURSOR, DANGER, INK, Icon, MUTED, WARNING};
use crate::{ssh_hosts::Host, ssh_manager::Manager as SshManager};
use alacritty_terminal::{term::TermMode, vte::ansi::CursorShape};
use anyhow::{Context, Result};
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use std::{
    collections::VecDeque,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};
use tide_terminal::{
    append::{AppendMode, FollowUp, Prepared, append_file},
    capture::Recording,
    config::{Config, GpuMode},
    history::{History, HistoryEntry},
    rules::RuleSpec,
    session::{Event, Launch, Options, Session},
};

#[derive(Default)]
pub struct UiOptions {
    pub working_directory: Option<PathBuf>,
    pub execute: Vec<String>,
    pub hold: bool,
    pub gpu: Option<GpuMode>,
    pub shell: Option<String>,
    pub profile: Option<String>,
    pub clean: bool,
    pub private: bool,
    pub demo: bool,
    pub qa: bool,
    pub screenshot: Option<PathBuf>,
    pub exit_after: Option<Duration>,
    pub event_log: Option<PathBuf>,
}

pub fn launch(mut options: UiOptions) -> Result<()> {
    let startup_config = Config::load_profile(options.profile.as_deref())?;
    let gpu_mode = options.gpu.unwrap_or(startup_config.graphics.adapter);
    tide_terminal::graphics_startup::prepare(gpu_mode)?;
    tide_terminal::platform::configure_gui_allocator();
    if let Some(path) = &options.working_directory {
        let path = path
            .canonicalize()
            .context("Open terminal working directory")?;
        anyhow::ensure!(
            path.is_dir(),
            "Terminal working directory is not a directory"
        );
        options.working_directory = Some(path);
    }
    let icon = image::load_from_memory_with_format(
        include_bytes!("../assets/branding/window-icon.png"),
        image::ImageFormat::Png,
    )
    .context("Could not decode the bundled Tide icon")?
    .into_rgba8();
    let title = if options.qa {
        "Tide Terminal QA"
    } else {
        "Tide Terminal"
    };
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([startup_config.window.width, startup_config.window.height])
            .with_min_inner_size([640., 420.])
            .with_transparent(true)
            .with_app_id("tide-terminal")
            .with_icon(egui::IconData {
                width: icon.width(),
                height: icon.height(),
                rgba: icon.into_raw(),
            })
            .with_title(title),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: crate::gpu::configuration(gpu_mode),
        ..Default::default()
    };
    eframe::run_native(
        "Tide Terminal",
        native,
        Box::new(move |cc| Ok(Box::new(App::new(cc, options)))),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))
}

struct Pane {
    resource_sidebar: bool,
    notification: Option<(u64, String)>,
    command_started: Option<(u64, Instant)>,
    completed_notice: Option<u64>,
    session: Session,
    label: String,
    initial_label: String,
    fixed_title: bool,
    cursor_motion: Option<CursorMotion>,
    selection_scroll_at: Instant,
    last_size: (u16, u16, u16, u16),
    visibility: f32,
    mouse_down: Option<u8>,
    scroll_pixels: f32,
}
#[derive(Default)]
struct RunForm {
    command: String,
    timeout: String,
    timeout_unit: DurationUnit,
    idle: String,
    idle_unit: DurationUnit,
    marker: String,
    pattern: String,
    force: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum DurationUnit {
    #[default]
    Seconds,
    Minutes,
    Hours,
}

impl DurationUnit {
    fn label(self) -> &'static str {
        match self {
            Self::Seconds => "seconds",
            Self::Minutes => "minutes",
            Self::Hours => "hours",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Seconds => "s",
            Self::Minutes => "m",
            Self::Hours => "h",
        }
    }
}

fn run_duration(text: &str, unit: DurationUnit) -> Result<Option<Duration>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let value = if text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        format!("{text}{}", unit.suffix())
    } else {
        text.to_owned()
    };
    let duration = humantime::parse_duration(&value)?;
    anyhow::ensure!(!duration.is_zero(), "Enter a duration greater than zero");
    Ok(Some(duration))
}

fn duration_field(
    ui: &mut egui::Ui,
    rects: &mut std::collections::BTreeMap<String, Rect>,
    id: &str,
    value: &mut String,
    unit: &mut DurationUnit,
) {
    ui.allocate_ui_with_layout(Vec2::new(270., 28.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        track(
            rects,
            id,
            ui.add(
                egui::TextEdit::singleline(value)
                    .id_salt(id)
                    .desired_width(160.)
                    .hint_text(theme::hint("No limit · e.g. 30")),
            )
            .on_hover_text("Enter a number and choose a unit. You can also type 30s, 5m, 2h, or 500ms; an explicit unit overrides the selector."),
        );
        let response = egui::ComboBox::from_id_salt((id, "unit"))
            .width(86.)
            .selected_text(unit.label())
            .show_ui(ui, |ui| {
                for choice in [DurationUnit::Seconds, DurationUnit::Minutes, DurationUnit::Hours] {
                    let response = ui.selectable_value(unit, choice, choice.label());
                    track(rects, &format!("{id}_{}", choice.suffix()), response);
                }
            });
        track(rects, &format!("{id}_unit"), response.response);
    });
}
#[derive(Clone, Copy)]
enum CloseTarget {
    Tab(u64),
    Window,
}
struct CloseRequest {
    target: CloseTarget,
    jobs: Vec<String>,
}

struct App {
    monitor: MonitorView,
    notifications: tide_terminal::notifications::Notifications,
    config: Config,
    config_checked: Instant,
    config_stamp: Option<u64>,
    config_reload_error: Option<String>,
    options: UiOptions,
    panes: Vec<Pane>,
    active: usize,
    scroll_active_tab: bool,
    tab_view_width: f32,
    error: Option<String>,
    close_request: Option<CloseRequest>,
    close_approved: bool,
    settings: bool,
    run_open: bool,
    append_open: bool,
    append_focus: bool,
    append_source: Option<(u64, Recording)>,
    append_mode: AppendMode,
    append_target: String,
    append_error: Option<String>,
    append_notice: Option<(String, Instant)>,
    followups: Vec<(u64, FollowUp)>,
    file_writes: Vec<crossbeam_channel::Receiver<std::result::Result<String, String>>>,
    history_open: bool,
    ssh: SshManager,
    history_query: String,
    history_rows: Vec<HistoryEntry>,
    history_focus: bool,
    run_focus: bool,
    settings_saved: Option<Instant>,
    form: RunForm,
    activity: VecDeque<String>,
    started: Instant,
    screenshot_requested: bool,
    event_log: Option<std::fs::File>,
    last_interaction: Instant,
    qa_rects: std::collections::BTreeMap<String, Rect>,
    last_qa: String,
    gpu_name: String,
    startup_command: Option<u64>,
}
impl App {
    fn new(cc: &eframe::CreationContext<'_>, options: UiOptions) -> Self {
        let mut config = Config::load_profile(options.profile.as_deref()).unwrap_or_default();
        if let Some(shell) = &options.shell {
            config.shell.program = shell.clone();
        }
        if let Some(gpu) = options.gpu {
            config.graphics.adapter = gpu;
        }
        config.privacy.private |= options.private;
        let font_error = theme::apply_preferences(
            &cc.egui_ctx,
            &config.appearance.font_file,
            &config.appearance.font_family,
        )
        .err()
        .map(|error| {
            theme::apply(&cc.egui_ctx);
            format!("{error:#}. Using the default font; correct Terminal font file in Settings.")
        });
        let mut event_log = options
            .event_log
            .as_ref()
            .and_then(|p| std::fs::File::create(p).ok());
        let gpu_name = if let Some(render) = &cc.wgpu_render_state {
            let info = render.adapter.get_info();
            if let Some(log) = &mut event_log {
                let _ = writeln!(
                    log,
                    "{}",
                    serde_json::json!({"gpu":{"name":info.name,"device_type":format!("{:?}",info.device_type),"backend":format!("{:?}",info.backend),"vendor":info.vendor,"device":info.device,"driver":info.driver}})
                );
            }
            format!("{} ({:?})", info.name, info.backend)
        } else {
            "No GPU adapter".into()
        };
        let wake = cc.egui_ctx.clone();
        let mut app = Self {
            monitor: MonitorView::default(),
            notifications: tide_terminal::notifications::Notifications::new(move || {
                wake.request_repaint()
            }),
            config,
            config_checked: Instant::now(),
            config_stamp: config_stamp(),
            config_reload_error: None,
            options,
            panes: vec![],
            active: 0,
            scroll_active_tab: false,
            tab_view_width: 0.,
            error: font_error,
            close_request: None,
            close_approved: false,
            settings: false,
            run_open: false,
            append_open: false,
            append_focus: false,
            append_source: None,
            append_mode: AppendMode::default(),
            append_target: String::new(),
            append_error: None,
            append_notice: None,
            followups: vec![],
            file_writes: vec![],
            history_open: false,
            ssh: SshManager::default(),
            history_query: String::new(),
            history_rows: vec![],
            history_focus: false,
            run_focus: false,
            settings_saved: None,
            form: RunForm {
                force: true,
                ..Default::default()
            },
            activity: VecDeque::new(),
            started: Instant::now(),
            screenshot_requested: false,
            event_log,
            last_interaction: Instant::now(),
            qa_rects: Default::default(),
            last_qa: String::new(),
            gpu_name,
            startup_command: None,
        };
        app.form.timeout_unit = configured_unit(&app.config.timers.default_unit);
        app.form.idle_unit = configured_unit(&app.config.timers.default_unit);
        if app.options.execute.is_empty() {
            app.open_shell(&cc.egui_ctx);
        } else {
            let mut options = app.base_options();
            options.launch = Launch::Command(app.options.execute.clone());
            let label = options.label();
            match Session::spawn(options) {
                Ok(session) => {
                    app.startup_command = Some(session.id);
                    app.push(session, label, &cc.egui_ctx);
                }
                Err(error) => app.error = Some(format!("Could not start command: {error:#}")),
            }
        }
        app
    }
    fn refresh_config(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(Duration::from_secs(1));
        if self.settings || self.config_checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.config_checked = Instant::now();
        let stamp = config_stamp();
        if stamp == self.config_stamp {
            return;
        }
        self.config_stamp = stamp;
        match Config::load_profile(self.options.profile.as_deref()) {
            Ok(mut config) => {
                if let Some(shell) = &self.options.shell {
                    config.shell.program = shell.clone();
                }
                if let Some(gpu) = self.options.gpu {
                    config.graphics.adapter = gpu;
                }
                config.privacy.private |= self.options.private;
                let restart = config.graphics.adapter != self.config.graphics.adapter
                    || config.appearance.font_file != self.config.appearance.font_file
                    || config.appearance.font_family != self.config.appearance.font_family
                    || config.window != self.config.window;
                if self.config_reload_error.as_ref() == self.error.as_ref() {
                    self.error = None;
                }
                self.config_reload_error = None;
                if !config.notifications.command_finished {
                    for pane in &mut self.panes {
                        if pane.completed_notice.take().is_some() {
                            self.notifications.close(pane.session.id);
                        }
                    }
                }
                self.config = config;
                if restart {
                    self.activity.push_front("Settings reloaded · renderer, font and window-size changes require a restart".into());
                }
                self.activity.push_front("Configuration reloaded".into());
            }
            Err(error) => {
                self.config_reload_error =
                    Some(format!("{error:#}. Keeping the last working settings."));
                self.error = self.config_reload_error.clone()
            }
        }
    }
    fn base_options(&self) -> Options {
        let cwd = self
            .panes
            .get(self.active)
            .map(|p| PathBuf::from(&p.session.state.lock().unwrap().cwd))
            .filter(|p| p.is_dir())
            .or_else(|| self.options.working_directory.clone())
            .or_else(|| {
                (!self.config.shell.working_directory.is_empty()).then(|| {
                    tide_terminal::config::expand_home(&self.config.shell.working_directory)
                })
            })
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp")));
        let mut o = Options::shell(&self.config.shell.program, cwd);
        o.launch = Launch::Shell {
            path: self.config.shell.program.clone(),
            clean: self.options.clean,
        };
        o.history = Some(crate::history_path());
        o.private = self.config.privacy.private;
        // GUI alerts route clicks to this window and session. CLI notifications
        // remain owned by the session supervisor.
        o.notifications = false;
        o.env.push(("TIDE_GUI_CURSOR".into(), "1".into()));
        o.suggestions = self.config.shell.enhanced_suggestions;
        o.history_lines = self.config.scrolling.history_lines;
        if let Some(profile) = &self.config.active_profile {
            o.env.push(("TIDE_PROFILE".into(), profile.clone()));
        }
        o
    }
    fn push(&mut self, session: Session, label: String, ctx: &egui::Context) {
        let c = ctx.clone();
        session.set_waker(move || c.request_repaint());
        ctx.animate_value_with_time(
            egui::Id::new(("tab_open", session.id)),
            0.,
            self.config.animation_duration(),
        );
        ctx.animate_value_with_time(
            egui::Id::new(("pane_visible", session.id)),
            0.,
            self.config.animation_duration(),
        );
        self.panes.push(Pane {
            resource_sidebar: self.config.resource_monitor.visible,
            notification: None,
            command_started: None,
            completed_notice: None,
            session,
            initial_label: label.clone(),
            fixed_title: false,
            label,
            cursor_motion: None,
            selection_scroll_at: Instant::now(),
            last_size: (0, 0, 0, 0),
            visibility: 0.,
            mouse_down: None,
            scroll_pixels: 0.,
        });
        self.active = self.panes.len() - 1;
        self.scroll_active_tab = true;
        ctx.request_repaint();
    }
    fn open_shell(&mut self, ctx: &egui::Context) {
        let o = self.base_options();
        let label = o.shell_name();
        match Session::spawn(o) {
            Ok(s) => self.push(s, label, ctx),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }
    fn open_ssh(&mut self, host: Host, ctx: &egui::Context) -> Result<()> {
        let mut options = self.base_options();
        options.launch = Launch::Command(host.argv()?);
        let session = Session::spawn(options).context("Launch OpenSSH")?;
        self.push(session, format!("SSH · {}", host.name), ctx);
        if let Some(pane) = self.panes.last_mut() {
            pane.fixed_title = true;
        }
        Ok(())
    }
    fn open_run(&mut self, ctx: &egui::Context) -> Result<()> {
        anyhow::ensure!(
            !self.form.command.trim().is_empty(),
            "Enter a command to run"
        );
        let mut o = self.base_options();
        o.launch = Launch::ShellCommand {
            shell: self.config.shell.program.clone(),
            command: self.form.command.clone(),
        };
        o.rules = RuleSpec {
            timeout: run_duration(&self.form.timeout, self.form.timeout_unit).context(
                "Allowed execution time: use a positive number or a duration such as 30s",
            )?,
            idle: run_duration(&self.form.idle, self.form.idle_unit)
                .context("Output idle limit: use a positive number or a duration such as 10s")?,
            literal: (!self.form.marker.is_empty()).then(|| self.form.marker.clone()),
            pattern: (!self.form.pattern.is_empty()).then(|| self.form.pattern.clone()),
            grace: self.config.stop_grace()?,
            force: self.form.force,
        };
        let s = Session::spawn(o)?;
        let label = self
            .form
            .command
            .split_whitespace()
            .next()
            .unwrap_or("Command");
        let label = std::path::Path::new(label)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.push(s, label, ctx);
        Ok(())
    }
    fn load_history(&mut self) {
        if self.config.privacy.private {
            self.history_rows.clear();
            return;
        }
        let cwd = self
            .panes
            .get(self.active)
            .map(|p| p.session.state.lock().unwrap().cwd.clone())
            .unwrap_or_default();
        match History::open(&crate::history_path())
            .and_then(|h| h.search(&self.history_query, &cwd, 50))
        {
            Ok(rows) => self.history_rows = rows,
            Err(e) => self.error = Some(e.to_string()),
        }
    }
    fn show_append(&mut self) {
        self.ssh.open = false;
        self.append_source = self.panes.get(self.active).and_then(|pane| {
            pane.session
                .state
                .lock()
                .unwrap()
                .recording
                .clone()
                .map(|source| (pane.session.id, source))
        });
        self.append_error = None;
        self.append_open = true;
        self.append_focus = true;
        self.run_open = false;
        self.history_open = false;
        self.settings = false;
    }
    fn queue_append(&mut self) -> Result<()> {
        let (session, source) = self
            .append_source
            .as_ref()
            .context("No tracked command is available in this tab")?;
        anyhow::ensure!(
            !self
                .followups
                .iter()
                .any(|(_, queued)| std::sync::Arc::ptr_eq(source, &queued.source)),
            "An action is already queued for this command"
        );
        let followup = FollowUp::new(
            source.clone(),
            self.append_mode,
            self.append_target.clone(),
            self.base_options(),
        )?;
        self.followups.push((*session, followup));
        self.append_notice = Some((
            "Appended action queued · waiting for source completion".into(),
            Instant::now(),
        ));
        self.activity
            .push_front("Appended action queued · original command will not be rerun".into());
        Ok(())
    }
    fn poll_followups(&mut self, ctx: &egui::Context) {
        let mut pending = Vec::new();
        for (source_session, followup) in std::mem::take(&mut self.followups) {
            if !self
                .panes
                .iter()
                .any(|pane| pane.session.id == source_session)
            {
                self.append_notice = Some((
                    "Queued append cancelled · source tab was closed".into(),
                    Instant::now(),
                ));
                self.activity
                    .push_front("Queued append cancelled · source tab was closed".into());
                continue;
            }
            match followup.prepare() {
                Ok(None) => pending.push((source_session, followup)),
                Ok(Some(Prepared::Skipped(code))) => {
                    let message = format!("&& action skipped · source exited with status {code}");
                    self.append_notice = Some((message.clone(), Instant::now()));
                    self.activity.push_front(message);
                }
                Ok(Some(Prepared::Command(options))) => {
                    if followup.mode == AppendMode::Pipe
                        && followup.source.lock().unwrap().truncated
                    {
                        self.activity.push_front(
                            "Processing retained output · source capture was truncated".into(),
                        );
                    }
                    let label = options
                        .label()
                        .split_whitespace()
                        .next()
                        .unwrap_or("Appended command")
                        .to_owned();
                    match Session::spawn(*options) {
                        Ok(session) => {
                            self.append_notice =
                                Some(("Appended command started".into(), Instant::now()));
                            self.push(session, label, ctx);
                        }
                        Err(error) => {
                            self.error = Some(format!("Could not run appended command: {error:#}"))
                        }
                    }
                }
                Ok(Some(Prepared::File {
                    path,
                    output,
                    truncated,
                })) => {
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    let ctx = ctx.clone();
                    self.file_writes.push(rx);
                    std::thread::spawn(move || {
                        let result = append_file(&path, &output)
                            .map(|size| {
                                format!(
                                    "Appended {size} bytes to {}{}",
                                    path.display(),
                                    if truncated {
                                        " · source capture truncated"
                                    } else {
                                        ""
                                    }
                                )
                            })
                            .map_err(|error| {
                                format!("Could not append to {}: {error:#}", path.display())
                            });
                        let _ = tx.send(result);
                        ctx.request_repaint();
                    });
                }
                Err(error) => {
                    self.error = Some(format!("Could not prepare appended action: {error:#}"))
                }
            }
        }
        self.followups = pending;
        self.file_writes
            .retain(|receiver| match receiver.try_recv() {
                Ok(Ok(message)) => {
                    self.append_notice = Some((message.clone(), Instant::now()));
                    self.activity.push_front(message);
                    false
                }
                Ok(Err(error)) => {
                    self.error = Some(error);
                    false
                }
                Err(crossbeam_channel::TryRecvError::Empty) => true,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.error = Some("File append worker stopped unexpectedly".into());
                    false
                }
            });
        self.activity.truncate(30);
        if !self.followups.is_empty() || !self.file_writes.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }
    fn poll(&mut self) {
        for (i, pane) in self.panes.iter_mut().enumerate() {
            if self.config.tabs.title == "last-command" && !pane.fixed_title {
                if let Some(label) = command_label(&pane.session.state.lock().unwrap().last_command)
                {
                    pane.label = label
                        .chars()
                        .take(self.config.tabs.max_title_length)
                        .collect();
                }
            } else {
                pane.label = pane.initial_label.clone();
            }
            // Persistent state survives the bounded output-event queue.
            let attention = {
                let state = pane.session.state.lock().unwrap();
                state
                    .attention
                    .as_ref()
                    .filter(|_| self.config.notifications.input_required && state.running)
                    .map(|message| (state.run_id, message.clone()))
            };
            if attention != pane.notification {
                if let Some((run, message)) = &attention {
                    self.notifications
                        .show(pane.session.id, *run, message.clone());
                } else {
                    self.notifications.close(pane.session.id);
                }
                pane.notification = attention;
            }
            for event in pane.session.events.try_iter() {
                if let Some(log) = &mut self.event_log {
                    let _ = writeln!(log, "{}", serde_json::json!({"pane":i,"event":event}));
                }
                match &event {
                    Event::Started {
                        run_id,
                        managed: true,
                        ..
                    }
                    | Event::CommandStarted { run_id, .. } => {
                        pane.command_started = Some((*run_id, Instant::now()));
                        if pane.completed_notice.take().is_some() && pane.notification.is_none() {
                            self.notifications.close(pane.session.id);
                        }
                    }
                    Event::CommandEnded { run_id, .. } | Event::Exited { run_id, .. } => {
                        if let Some((id, started)) = pane.command_started.take()
                            && id == *run_id
                            && self.config.notifications.command_finished
                            && started.elapsed()
                                >= self.config.notification_minimum().unwrap_or(Duration::MAX)
                        {
                            self.notifications.show(
                                pane.session.id,
                                *run_id,
                                "Command finished".into(),
                            );
                            pane.completed_notice = Some(*run_id);
                        }
                    }
                    _ => {}
                }
                let msg = match event {
                    Event::Attention { message, .. } => Some(message),
                    Event::RuleTriggered { reason, .. } => Some(reason),
                    Event::Stopping { reason, .. } => Some(reason),
                    Event::Escalated { .. } => Some("Grace period ended · forced stop".into()),
                    Event::Exited { code, .. } => {
                        if pane.completed_notice.is_none() {
                            self.notifications.close(pane.session.id);
                        }
                        Some(format!("Run exited with status {code}"))
                    }
                    Event::Error { message } => {
                        self.error = Some(message.clone());
                        Some(message)
                    }
                    _ => None,
                };
                if let Some(msg) = msg {
                    self.activity.push_front(msg);
                    self.activity.truncate(30);
                }
            }
        }
    }
    fn request_close(&mut self, target: CloseTarget, ctx: &egui::Context) {
        let jobs = self
            .panes
            .iter()
            .filter(|pane| match target {
                CloseTarget::Tab(id) => pane.session.id == id,
                CloseTarget::Window => true,
            })
            .flat_map(|pane| pane.session.active_processes())
            .collect::<Vec<_>>();
        if jobs.is_empty() {
            self.finish_close(target, ctx);
        } else {
            self.run_open = false;
            self.append_open = false;
            self.settings = false;
            self.history_open = false;
            self.ssh.open = false;
            self.error = None;
            self.close_request = Some(CloseRequest { target, jobs });
        }
    }
    fn finish_close(&mut self, target: CloseTarget, ctx: &egui::Context) {
        self.close_request = None;
        match target {
            CloseTarget::Tab(id) => {
                if let Some(index) = self.panes.iter().position(|pane| pane.session.id == id) {
                    self.notifications.close(id);
                    self.panes.remove(index);
                    // Drop the entire pane before asking glibc to return free pages.
                    tide_terminal::platform::reclaim_idle_memory();
                    if index < self.active {
                        self.active -= 1;
                    }
                    self.active = self.active.min(self.panes.len().saturating_sub(1));
                    self.scroll_active_tab = true;
                    ctx.request_repaint();
                }
            }
            CloseTarget::Window => {
                self.close_approved = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
    fn close_dialog(&mut self, ctx: &egui::Context) {
        let Some(request) = &self.close_request else {
            return;
        };
        let target = request.target;
        let mut cancel = false;
        let mut confirm = false;
        theme::dialog(ctx, "close_confirmation").show(ctx, |ui| {
            ui.set_width((ctx.screen_rect().width() - 96.).clamp(300., 480.));
            cancel = theme::heading(
                ui,
                match target {
                    CloseTarget::Tab(_) => "Close this terminal?",
                    CloseTarget::Window => "Close Tide?",
                },
            );
            ui.label(
                "Programs are still running. Closing will stop them and may discard unsaved work.",
            );
            ui.add_space(12.);
            egui::ScrollArea::vertical()
                .max_height(130.)
                .show(ui, |ui| {
                    for job in &request.jobs {
                        ui.label(theme::hint(job));
                    }
                });
            ui.add_space(20.);
            ui.horizontal(|ui| {
                cancel |=
                    track(&mut self.qa_rects, "close_cancel", ui.button("Keep open")).clicked();
                confirm = track(
                    &mut self.qa_rects,
                    "close_confirm",
                    ui.add(theme::primary("Stop and close")),
                )
                .clicked();
            });
        });
        // Require an explicit decision. The click that opens a reused modal must
        // not immediately dismiss it through the backdrop. Escape remains cancel.
        cancel |= ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        if confirm {
            self.finish_close(target, ctx);
        } else if cancel {
            self.close_request = None;
        }
    }
    fn modal_open(&self) -> bool {
        self.close_request.is_some()
            || self.settings
            || self.run_open
            || self.history_open
            || self.append_open
            || self.ssh.open
            || self.error.is_some()
    }
    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.options.screenshot.is_some()
            && ctx.input_mut(|i| {
                i.consume_key(
                    egui::Modifiers {
                        ctrl: true,
                        shift: true,
                        ..Default::default()
                    },
                    Key::S,
                )
            })
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        if self.close_request.is_some() {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
                self.close_request = None;
            }
            return;
        }
        let (new, run, history, settings, close, next, zoom_in, append, quit) =
            ctx.input_mut(|i| {
                let keys = &self.config.keybindings;
                (
                    consume_binding(i, &keys.new_tab),
                    consume_binding(i, &keys.run_command),
                    consume_binding(i, &keys.history),
                    consume_binding(i, &keys.settings),
                    consume_binding(i, &keys.close_tab),
                    consume_binding(i, &keys.next_tab),
                    consume_binding(i, &keys.zoom_in),
                    consume_binding(i, &keys.append),
                    consume_binding(i, &keys.close_window),
                )
            });
        if !self.modal_open()
            && ctx.input_mut(|input| {
                consume_binding(input, &self.config.keybindings.resource_monitor)
            })
            && let Some(pane) = self.panes.get_mut(self.active)
        {
            pane.resource_sidebar = !pane.resource_sidebar;
        }
        if quit {
            self.request_close(CloseTarget::Window, ctx);
            return;
        }
        if new {
            self.open_shell(ctx);
        }
        if append {
            self.show_append();
        }
        if run {
            self.ssh.open = false;
            self.append_open = false;
            self.run_open = true;
            self.run_focus = true;
            self.settings = false;
            self.history_open = false;
        }
        if history {
            self.ssh.open = false;
            self.append_open = false;
            self.history_open = true;
            self.history_focus = true;
            self.settings = false;
            self.run_open = false;
            self.load_history();
        }
        if settings {
            self.ssh.open = false;
            self.append_open = false;
            self.settings = !self.settings;
            self.run_open = false;
            self.history_open = false;
        }
        if close && !self.panes.is_empty() {
            self.request_close(CloseTarget::Tab(self.panes[self.active].session.id), ctx);
        }
        if next && !self.panes.is_empty() {
            self.active = (self.active + 1) % self.panes.len();
            self.scroll_active_tab = true;
        }
        if (self.settings || self.history_open || self.run_open || self.append_open)
            && !ctx.memory(|memory| memory.any_popup_open())
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape))
        {
            self.settings = false;
            self.history_open = false;
            self.run_open = false;
            self.append_open = false;
        }
        if zoom_in {
            self.config.appearance.font_size = (self.config.appearance.font_size + 1.).min(32.);
        }
    }
    fn toolbar(&mut self, ctx: &egui::Context, reveal: f32) {
        let mut close = None;
        let mut new_shell = false;
        if reveal > 0.001 {
            // Reserve only the space the revealed tabs need. The action panel
            // floats independently so one terminal can use the top of the window.
            egui::TopBottomPanel::top("session_bar")
                .show_separator_line(false)
                .exact_height(48. * reveal)
                .frame(egui::Frame::NONE.fill(Color32::from_rgba_unmultiplied(
                    BG.r(),
                    BG.g(),
                    BG.b(),
                    (self.config.appearance.opacity * 255.) as u8,
                )))
                .show(ctx, |_| {});
            egui::Area::new("terminal_tabs".into())
                .anchor(Align2::LEFT_TOP, Vec2::new(10., 6.))
                .order(egui::Order::Middle)
                .movable(false)
                .fade_in(false)
                .show(ctx, |ui| {
                    if self.close_request.is_some() {
                        ui.disable();
                    }
                    let mut clip = ctx.screen_rect();
                    clip.max.y = clip.top() + 48. * reveal;
                    ui.set_clip_rect(clip);
                    ui.spacing_mut().item_spacing.x = 8.;
                    let tab_width = (ctx.screen_rect().width() - 348.).max(100.);
                    ui.set_width(tab_width);
                    if (self.tab_view_width - tab_width).abs() > 1. {
                        self.scroll_active_tab = true;
                        self.tab_view_width = tab_width;
                    }
                    ui.allocate_ui_with_layout(
                        Vec2::new(tab_width, 40.),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_size(Vec2::new(tab_width, 40.));
                            self.qa_rects.insert("tab_strip".into(), ui.max_rect());
                            egui::ScrollArea::horizontal()
                                .id_salt("session_tabs")
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.;
                                    ui.horizontal(|ui| {
                                        for (i, pane) in self.panes.iter().enumerate() {
                                            let opening = ctx.animate_value_with_time(
                                                egui::Id::new(("tab_open", pane.session.id)),
                                                1.,
                                                self.config.animation_duration(),
                                            );
                                            let selected = ctx.animate_value_with_time(
                                                egui::Id::new(("tab_selected", pane.session.id)),
                                                f32::from(i == self.active),
                                                0.16,
                                            );
                                            ui.scope(|ui| {
                                                ui.multiply_opacity(
                                                    reveal
                                                        * (0.74 + 0.26 * selected)
                                                        * (0.45 + 0.55 * opening),
                                                );

                                                let state = pane.session.state.lock().unwrap();
                                                let active = i == self.active;
                                                let (rect, response) = ui.allocate_exact_size(
                                                    Vec2::new(142., 30.),
                                                    Sense::click(),
                                                );
                                                response.widget_info(|| {
                                                    egui::WidgetInfo::selected(
                                                        egui::WidgetType::SelectableLabel,
                                                        ui.is_enabled(),
                                                        active,
                                                        &pane.label,
                                                    )
                                                });
                                                let close_rect = Rect::from_center_size(
                                                    Pos2::new(rect.right() - 15., rect.center().y),
                                                    Vec2::splat(22.),
                                                );
                                                let close_response = ui
                                                    .interact(
                                                        close_rect,
                                                        ui.id().with(("close_tab", i)),
                                                        Sense::click(),
                                                    )
                                                    .on_hover_text(format!(
                                                        "Close terminal · {}",
                                                        self.config.keybindings.close_tab
                                                    ));
                                                if selected > 0.
                                                    || response.hovered()
                                                    || close_response.hovered()
                                                {
                                                    ui.painter().rect_filled(
                                                        rect,
                                                        5.,
                                                        if selected > 0. {
                                                            Color32::from_rgba_unmultiplied(
                                                                43,
                                                                48,
                                                                56,
                                                                (255. * selected) as u8,
                                                            )
                                                        } else {
                                                            Color32::from_rgb(34, 38, 45)
                                                        },
                                                    );
                                                }
                                                if selected > 0. {
                                                    ui.painter().line_segment(
                                                        [
                                                            rect.left_bottom() + Vec2::new(9., -1.),
                                                            rect.right_bottom()
                                                                + Vec2::new(-9., -1.),
                                                        ],
                                                        Stroke::new(
                                                            1.5_f32,
                                                            ACCENT.gamma_multiply(selected),
                                                        ),
                                                    );
                                                }
                                                if response.has_focus() {
                                                    ui.painter().rect_stroke(
                                                        rect.shrink(1.),
                                                        5.,
                                                        Stroke::new(1.0_f32, ACCENT),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                }
                                                let icon_rect = Rect::from_center_size(
                                                    Pos2::new(rect.left() + 16., rect.center().y),
                                                    Vec2::splat(16.),
                                                );
                                                if state.attention.is_some() {
                                                    ui.painter().circle_filled(
                                                        icon_rect.center(),
                                                        3.,
                                                        WARNING,
                                                    );
                                                } else {
                                                    theme::icon(
                                                        ui,
                                                        icon_rect,
                                                        Icon::Terminal,
                                                        if active { INK } else { MUTED },
                                                    );
                                                }
                                                let text_color = if active { INK } else { MUTED };
                                                let text_left = rect.left() + 31.;
                                                let title = ui.fonts(|fonts| {
                                                    fonts.layout_job(tab_title_job(
                                                        &pane.label,
                                                        (close_rect.left() - text_left - 4.)
                                                            .max(1.),
                                                        text_color,
                                                    ))
                                                });
                                                ui.painter().galley(
                                                    Pos2::new(
                                                        text_left,
                                                        rect.center().y - title.size().y / 2.,
                                                    ),
                                                    title,
                                                    text_color,
                                                );
                                                if selected > 0.
                                                    || response.hovered()
                                                    || close_response.hovered()
                                                {
                                                    theme::icon(
                                                        ui,
                                                        close_rect,
                                                        Icon::Close,
                                                        if close_response.hovered() {
                                                            INK
                                                        } else {
                                                            MUTED
                                                        },
                                                    );
                                                }
                                                self.qa_rects.insert(format!("tab_{i}"), rect);
                                                self.qa_rects
                                                    .insert(format!("tab_close_{i}"), close_rect);
                                                if close_response.clicked() {
                                                    close = Some(i);
                                                } else if response.clicked() {
                                                    self.active = i;
                                                    self.scroll_active_tab = true;
                                                }
                                                if self.scroll_active_tab && active {
                                                    response
                                                        .scroll_to_me(Some(egui::Align::Center));
                                                    self.scroll_active_tab = false;
                                                }
                                                response.on_hover_text(format!(
                                                    "{}\n{}",
                                                    pane.label,
                                                    theme::short_path(&state.cwd)
                                                ));
                                            });
                                        }
                                    });
                                });
                        },
                    );
                });
        }
        egui::Area::new("terminal_actions".into())
            .anchor(Align2::RIGHT_TOP, Vec2::new(-10., 6.))
            .order(egui::Order::Middle)
            .movable(false)
            .fade_in(false)
            .show(ctx, |ui| {
                    if self.close_request.is_some() { ui.disable(); }
                    let panel = egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(35, 41, 50, 218))
                        .stroke(Stroke::new(1_f32, Color32::from_white_alpha(24)))
                        .corner_radius(14)
                        .shadow(egui::epaint::Shadow { offset: [0, 5], blur: 16, spread: 0, color: Color32::from_black_alpha(60) })
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 6.;
                            ui.spacing_mut().button_padding = Vec2::new(10., 6.);
                            let widgets = &mut ui.visuals_mut().widgets;
                            widgets.inactive.weak_bg_fill = Color32::from_rgba_unmultiplied(62, 71, 84, 135);
                            widgets.inactive.bg_stroke = Stroke::new(1_f32, Color32::from_white_alpha(8));
                            widgets.hovered.weak_bg_fill = Color32::from_rgba_unmultiplied(81, 103, 132, 190);
                            widgets.hovered.bg_stroke = Stroke::new(1_f32, Color32::from_white_alpha(28));
                            widgets.active.weak_bg_fill = Color32::from_rgba_unmultiplied(77, 112, 159, 210);
                            ui.horizontal(|ui| {
                                new_shell = track(&mut self.qa_rects, "new_tab", glass_icon_button(ui, Icon::Plus, &format!("New terminal · {}", self.config.keybindings.new_tab))).clicked();
                                if track(&mut self.qa_rects, "run", glass_text_button(ui, "Run", 48.).on_hover_text(format!("Run a command with stop rules · {}", self.config.keybindings.run_command))).clicked() {
                                    self.append_open = false; self.run_open = true; self.run_focus = true; self.settings = false; self.history_open = false;
                                }
                                if track(&mut self.qa_rects, "append", glass_text_button(ui, "Append", 66.).on_hover_text(format!("Append &&, process captured output with |, or append to a file with >> · {}", self.config.keybindings.append))).clicked() { self.show_append(); }
                                if track(&mut self.qa_rects, "history", glass_text_button(ui, "History", 66.).on_hover_text(format!("Search command history · {}", self.config.keybindings.history))).clicked() {
                                    self.append_open = false; self.history_open = true; self.history_focus = true; self.run_open = false; self.settings = false; self.load_history();
                                }
                                if track(&mut self.qa_rects, "ssh_manager", glass_text_button(ui, "SSH", 46.).on_hover_text("Open SSH Manager")).clicked() {
                                    self.append_open = false; self.history_open = false; self.run_open = false; self.settings = false; self.ssh.open(ctx);
                                }
                                if let Some(pane) = self.panes.get_mut(self.active) {
                                    let action = if pane.resource_sidebar { "Hide resource monitor" } else { "Show resource monitor" };
                                    if track(&mut self.qa_rects, "resource_monitor_toggle", glass_icon_button(ui, Icon::Monitor, &format!("{action} · {}", self.config.keybindings.resource_monitor))).clicked() {
                                        pane.resource_sidebar = !pane.resource_sidebar;
                                    }
                                }
                                if track(&mut self.qa_rects, "settings", glass_icon_button(ui, Icon::Settings, &format!("Settings · {}", self.config.keybindings.settings) )).clicked() {
                                    self.append_open = false; self.settings = !self.settings; self.run_open = false; self.history_open = false;
                                }
                            });
                        });
                    self.qa_rects.insert("action_panel".into(), panel.response.rect);
            });
        if let Some(index) = close {
            self.request_close(CloseTarget::Tab(self.panes[index].session.id), ctx);
        }
        if new_shell {
            self.open_shell(ctx);
        }
        egui::TopBottomPanel::bottom("status")
            .exact_height(26.)
            .frame(
                egui::Frame::NONE
                    .fill(CHROME)
                    .inner_margin(egui::Margin::symmetric(14, 3)),
            )
            .show(ctx, |ui| {
                if let Some(pane) = self.panes.get(self.active) {
                    let state = pane.session.state.lock().unwrap();
                    ui.horizontal(|ui| {
                        let (folder, _) =
                            ui.allocate_exact_size(Vec2::new(16., 16.), Sense::hover());
                        theme::icon(ui, folder, Icon::Folder, MUTED);
                        let width = (ui.available_width() - 220.).max(100.);
                        ui.allocate_ui_with_layout(
                            Vec2::new(width, 18.),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(theme::short_path(&state.cwd))
                                            .size(12.)
                                            .color(MUTED),
                                    )
                                    .halign(egui::Align::Min)
                                    .truncate(),
                                )
                                .on_hover_text(&state.cwd);
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (status, color) = if state.attention.is_some() {
                                ("Input requested".to_owned(), WARNING)
                            } else if let Some(code) = state.exit_code {
                                (
                                    format!(
                                        "Exited {}",
                                        state
                                            .exit_signal
                                            .clone()
                                            .unwrap_or_else(|| code.to_string())
                                    ),
                                    if code == 0 { MUTED } else { DANGER },
                                )
                            } else if state.stop_reason.is_some() {
                                ("Stopping".into(), WARNING)
                            } else if state.at_prompt {
                                ("Ready".into(), MUTED)
                            } else {
                                ("Running".into(), INK)
                            };
                            ui.label(RichText::new(status).size(12.).color(color));
                            if !state.at_prompt {
                                ui.label(
                                    RichText::new(theme::duration(state.elapsed))
                                        .size(12.)
                                        .color(MUTED),
                                );
                            }
                            if self.config.privacy.private {
                                ui.label(RichText::new("Private").size(12.).color(MUTED));
                            }
                        });
                    });
                } else {
                    ui.label(RichText::new("No open terminals").size(12.).color(MUTED));
                }
            });
    }
    fn dialogs(&mut self, ctx: &egui::Context) {
        if self.close_request.is_some() {
            self.close_dialog(ctx);
            return;
        }
        let width = (ctx.screen_rect().width() - 96.).clamp(320., 568.);
        let body_height = (ctx.screen_rect().height() - 230.).max(120.);
        if self.ssh.open {
            if let Some(host) = self.ssh.show(ctx, &mut self.qa_rects, width, body_height) {
                match self.open_ssh(host, ctx) {
                    Ok(()) => self.ssh.open = false,
                    Err(error) => self.ssh.error = Some(format!("{error:#}")),
                }
            }
            return;
        }
        if self.settings {
            let mut close = false;
            let mut changed = false;
            let modal = theme::dialog(ctx, "settings_dialog").show(ctx, |ui| {
                ui.set_width(width);
                close = theme::heading(ui, "Settings");
                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .max_height(body_height)
                    .show(ui, |ui| {
                        ui.label(theme::help(format!("Configuration: {}", tide_terminal::config::config_path().display())));
                        if let Some(profile)=&self.config.active_profile { ui.label(theme::help(format!("Active profile: {profile}"))); }
                        if ui.button("Open configuration file").clicked() {
                            let path=tide_terminal::config::config_path();
                            std::thread::spawn(move || { let _=std::process::Command::new("xdg-open").arg(path).status(); });
                        }
                        ui.label(theme::help("File changes reload automatically while Settings is closed. Invalid edits keep the last working settings. GPU, fonts and window size need a restart; shell and scrollback changes apply to new tabs."));
                        theme::section(ui, "Appearance");
                        egui::Grid::new("appearance_grid")
                            .num_columns(2)
                            .spacing([24., 14.])
                            .show(ui, |ui| {
                                ui.label("Background opacity");
                                ui.allocate_ui_with_layout(
                                    Vec2::new(248., 28.),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        changed |= track(
                                            &mut self.qa_rects,
                                            "opacity",
                                            ui.add(
                                                egui::Slider::new(
                                                    &mut self.config.appearance.opacity,
                                                    0.3..=1.,
                                                )
                                                .show_value(false),
                                            ),
                                        )
                                        .changed();
                                        ui.label(
                                            RichText::new(format!(
                                                "{:.0}%",
                                                self.config.appearance.opacity * 100.
                                            ))
                                            .color(MUTED),
                                        );
                                    },
                                );
                                ui.end_row();
                                ui.label("Terminal font size");
                                changed |= ui
                                    .add(
                                        egui::Slider::new(&mut self.config.appearance.font_size, 10.0..=32.0)
                                            .fixed_decimals(0)
                                            .suffix(" px"),
                                    )
                                    .changed();
                                ui.end_row();
                            });
                        ui.label("Terminal font file (restart required)");
                        changed |= track(&mut self.qa_rects, "font_file", ui.add(egui::TextEdit::singleline(&mut self.config.appearance.font_file).desired_width(f32::INFINITY).hint_text("Default, or an absolute path to a monospace .ttf / .otf font"))).changed();
                        ui.add_space(8.);
                        changed |= ui
                            .checkbox(&mut self.config.cursor.animation, "Animate cursor trail")
                            .changed();
                        ui.horizontal(|ui| {
                            ui.label("Cursor trail delay");
                            changed |= ui.add_enabled(
                                self.config.cursor.animation,
                                egui::DragValue::new(&mut self.config.cursor.trail_delay_ms)
                                    .range(0..=1000).suffix(" ms"),
                            ).on_hover_text("Time at the destination before the trail follows. Set to 0 to turn trails off.").changed();
                        });
                        ui.label(theme::help(format!("Save preferences to {}. Font-file and renderer changes apply after restarting Tide.", tide_terminal::config::config_path().display())));
                        ui.add_space(8.);
                        ui.separator();
                        theme::section(ui, "Shell & sessions");
                        ui.horizontal(|ui| {
                            ui.label("Default shell");
                            let name = std::path::Path::new(&self.config.shell.program)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy();
                            egui::ComboBox::from_id_salt("shell")
                                .width(200.)
                                .selected_text(name)
                                .show_ui(ui, |ui| {
                                    for shell in ["/bin/bash", "/bin/zsh", "/usr/bin/fish"] {
                                        changed |= ui
                                            .selectable_value(
                                                &mut self.config.shell.program,
                                                shell.into(),
                                                shell,
                                            )
                                            .changed();
                                    }
                                });
                        });
                        ui.add_space(6.);
                        changed |= ui
                            .checkbox(
                                &mut self.config.shell.enhanced_suggestions,
                                "Inline command suggestions",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut self.config.privacy.private,
                                "Start new sessions without history",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut self.config.notifications.input_required,
                                "Desktop notifications for input prompts",
                            )
                            .changed();
                        ui.label(
                            theme::help("The default shell applies to new tabs and Run commands. Existing shells keep running."),
                        );
                        ui.add_space(12.);
                        ui.separator();
                        ui.add_space(8.);
                        ui.horizontal(|ui| {
                            ui.label("Renderer (restart required)");
                            let combo = egui::ComboBox::from_id_salt("gpu_mode")
                                .selected_text(self.config.graphics.adapter.label())
                                .show_ui(ui, |ui| {
                                    for mode in [GpuMode::Integrated, GpuMode::Discrete, GpuMode::Auto, GpuMode::Software] {
                                        changed |= ui.selectable_value(&mut self.config.graphics.adapter, mode, mode.label()).changed();
                                    }
                                });
                            self.qa_rects.insert("gpu_mode".into(), combo.response.rect);
                        });
                        ui.label(theme::help("Save, then restart Tide to change renderer. Integrated and Discrete require that GPU; Software requires an available CPU graphics driver."));
                        ui.label(
                            RichText::new(format!("Active renderer: {}", self.gpu_name))
                                .small()
                                .color(MUTED),
                        );
                    });
                if changed {
                    self.settings_saved = None;
                }
                ui.add_space(16.);
                ui.horizontal(|ui| {
                    if self
                        .settings_saved
                        .is_some_and(|when| when.elapsed() < Duration::from_secs(3))
                    {
                        ui.label(RichText::new("Settings saved").small().color(MUTED));
                        ctx.request_repaint_after(Duration::from_secs(3));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if track(
                            &mut self.qa_rects,
                            "save_settings",
                            ui.add(theme::primary("Save changes")),
                        )
                        .clicked()
                        {
                            match theme::validate_preferences(&self.config.appearance.font_file, &self.config.appearance.font_family).and_then(|_| self.config.save()) {
                                Ok(()) => self.settings_saved = Some(Instant::now()),
                                Err(error) => self.error = Some(error.to_string()),
                            }
                        }
                    });
                });
            });
            if close || modal.should_close() {
                self.settings = false;
            }
        }
        if self.run_open {
            let mut close = false;
            let mut launch = false;
            let mut cancel = false;
            let modal = theme::dialog(ctx, "run_dialog").show(ctx, |ui| {
                ui.set_width(width);
                close = theme::heading(ui, "Run command");
                egui::ScrollArea::vertical().id_salt("run_scroll").max_height(body_height).show(ui, |ui| {
                    ui.label(theme::help("Start a command in its own terminal. Stop it when a time limit or output rule matches."));
                    ui.add_space(8.);
                    track(&mut self.qa_rects, "run_shell", ui.label(theme::help(format!("Shell: {} · Change in Settings", self.config.shell.program))).on_hover_text("Chosen in Settings → Default shell, or with the --shell launch option. Use this shell’s command syntax. Run starts a fresh instance of it with -c."));
                    ui.add_space(12.);
                    ui.label("Command");
                    let command = track(&mut self.qa_rects, "command", ui.add(egui::TextEdit::multiline(&mut self.form.command).id_salt("run_command").font(egui::TextStyle::Monospace).desired_width(f32::INFINITY).desired_rows(3).margin(egui::Margin::same(10)).hint_text(theme::hint("Enter a command to run, for example:\nsleep 30"))));
                    // A new Area first runs a disabled sizing pass. Keep the
                    // focus request pending until the actual input widget exists.
                    if self.run_focus && ui.is_enabled() && !ui.is_sizing_pass() {
                        command.request_focus();
                        self.run_focus = false;
                        ctx.request_repaint();
                    }
                    theme::section(ui, "Stop conditions");
                    egui::Grid::new("rules_form").num_columns(2).spacing([24., 12.]).show(ui, |ui| {
                        ui.label("Allowed execution time").on_hover_text("Stop after this much time has elapsed since the command started. Leave empty for no runtime limit.");
                        duration_field(ui, &mut self.qa_rects, "timeout", &mut self.form.timeout, &mut self.form.timeout_unit); ui.end_row();
                        ui.label("Output idle limit").on_hover_text("Stop if the program produces no visible output for this long. Output resets this timer; typing alone does not.");
                        duration_field(ui, &mut self.qa_rects, "idle", &mut self.form.idle, &mut self.form.idle_unit); ui.end_row();
                        ui.label("Output contains").on_hover_text("Stop when visible output contains this exact text. Matching is case sensitive.");
                        track(&mut self.qa_rects, "marker", ui.add(egui::TextEdit::singleline(&mut self.form.marker).id_salt("run_marker").desired_width(270.).hint_text(theme::hint("Exact text to stop on, e.g. DONE")))); ui.end_row();
                        ui.label("Output matches regex").on_hover_text("Stop when visible output matches a Rust regular expression. Leave empty to disable this rule.");
                        track(&mut self.qa_rects, "pattern", ui.add(egui::TextEdit::singleline(&mut self.form.pattern).id_salt("run_pattern").desired_width(270.).hint_text(theme::hint("Pattern to stop on, e.g. ERROR|FAILED")))); ui.end_row();
                    });
                    ui.label(theme::help("Choose seconds, minutes, or hours. You can also type 30s, 5m, 2h, or 500ms."));
                    ui.add_space(10.);
                    ui.checkbox(&mut self.form.force, format!("Force quit {} after a stop request", self.config.timers.stop_grace));
                    ui.label(theme::help("First match interrupts the command. Leave all rules empty for manual control."));
                    ui.add_space(8.);
                    ui.label(theme::help("Uses this tab’s working directory and a fresh shell. Aliases and local variables from an existing session are not copied."));
                });
                if let Some(error) = &self.form.error {
                    ui.add_space(8.);
                    track(&mut self.qa_rects, "run_error", ui.colored_label(DANGER, error));
                }
                ui.add_space(16.);
                ui.horizontal(|ui| {
                    ui.label(theme::help("Ctrl+C interrupts a running command."));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        launch = track(&mut self.qa_rects, "start_run", ui.add(theme::primary("Run command"))).clicked();
                        cancel = track(&mut self.qa_rects, "run_cancel", ui.add(egui::Button::new("Cancel").frame(false))).clicked();
                    });
                });
            });
            if close || cancel || modal.should_close() {
                self.run_open = false;
            }
            if launch {
                match self.open_run(ctx) {
                    Ok(()) => {
                        self.run_open = false;
                        self.form.error = None;
                    }
                    Err(error) => self.form.error = Some(format!("{error:#}")),
                }
            }
        }
        if self.history_open {
            let mut close = false;
            let mut selected = None;
            let modal = theme::dialog(ctx, "history_dialog").show(ctx, |ui| {
                ui.set_width(width);
                close = theme::heading(ui, "Command history");
                let query = track(
                    &mut self.qa_rects,
                    "history_query",
                    ui.add(
                        egui::TextEdit::singleline(&mut self.history_query)
                            .desired_width(f32::INFINITY)
                            .margin(egui::Margin::same(10))
                            .hint_text(theme::hint("Search saved commands by name or arguments")),
                    ),
                );
                if self.history_focus {
                    query.request_focus();
                    self.history_focus = false;
                }
                if query.changed() {
                    self.load_history();
                }
                ui.add_space(8.);
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("history_scroll")
                    .max_height(body_height.min(360.))
                    .min_scrolled_height(120.)
                    .show(ui, |ui| {
                        if self.history_rows.is_empty() {
                            ui.add_space(20.);
                            ui.label(if self.config.privacy.private {
                                "History is paused for private sessions."
                            } else {
                                "No matching commands."
                            });
                            ui.add_space(20.);
                        }
                        for (index, entry) in self.history_rows.iter().enumerate() {
                            let (rect, response) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 58.),
                                Sense::click(),
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    &entry.command,
                                )
                            });
                            if response.hovered() || response.has_focus() {
                                ui.painter()
                                    .rect_filled(rect, 5., Color32::from_rgb(39, 44, 53));
                            }
                            let painter = ui.painter().with_clip_rect(rect.shrink(6.));
                            painter.text(
                                rect.min + Vec2::new(10., 9.),
                                Align2::LEFT_TOP,
                                &entry.command,
                                FontId::monospace(13.),
                                INK,
                            );
                            painter
                                .with_clip_rect(Rect::from_min_max(
                                    rect.min,
                                    rect.max - Vec2::new(84., 0.),
                                ))
                                .text(
                                    rect.min + Vec2::new(10., 33.),
                                    Align2::LEFT_TOP,
                                    format!("{}    {}", entry.shell, theme::short_path(&entry.cwd)),
                                    FontId::proportional(11.5),
                                    MUTED,
                                );
                            painter.text(
                                rect.right_top() + Vec2::new(-10., 33.),
                                Align2::RIGHT_TOP,
                                format!("Exit {}", entry.exit_code),
                                FontId::proportional(11.5),
                                if entry.exit_code == 0 { MUTED } else { DANGER },
                            );
                            let clicked = response.clicked();
                            track(
                                &mut self.qa_rects,
                                &format!("history_result_{index}"),
                                response.on_hover_text(&entry.command),
                            );
                            if clicked {
                                selected = Some(entry.command.clone());
                            }
                        }
                    });
                ui.add_space(12.);
                ui.label(
                    theme::help("Select a result to insert it at the shell prompt. Press Enter in the terminal when you’re ready to run it."),
                );
            });
            if close || modal.should_close() {
                self.history_open = false;
            }
            if let Some(command) = selected
                && let Some(pane) = self.panes.get(self.active)
            {
                if pane.session.state.lock().unwrap().at_prompt {
                    match pane.session.insert_command(&command) {
                        Ok(()) => self.history_open = false,
                        Err(error) => self.error = Some(error.to_string()),
                    }
                } else {
                    self.error = Some(
                        "Select a terminal at its shell prompt before inserting a command.".into(),
                    );
                }
            }
        }
        if self.append_open {
            let mut close = false;
            let mut submit = false;
            let mut cancel_queued = false;
            let modal = theme::dialog(ctx, "append_dialog").show(ctx, |ui| {
                ui.set_width(width);
                close = theme::heading(ui, "Append to command");
                let pending=self.append_source.as_ref().is_some_and(|(_,source)| self.followups.iter().any(|(_,queued)|std::sync::Arc::ptr_eq(source,&queued.source)));
                egui::ScrollArea::vertical().id_salt("append_scroll").max_height(body_height).show(ui, |ui| {
                if let Some((_, source)) = &self.append_source {
                    let run = source.lock().unwrap();
                    ui.label(theme::help("Original command"));
                    ui.add(egui::Label::new(RichText::new(&run.command).monospace()).wrap());
                    ui.label(theme::help(match run.exit_code {Some(code)=>format!("Finished · exit status {code}"),None=>"Running · the appended action waits for completion".into()}));
                    if run.truncated {ui.label(RichText::new("Captured output was truncated; only retained text is available.").color(WARNING));}
                } else {
                    ui.label(theme::help("Run a command in this tab first. Shell command tracking is required."));
                }
                ui.add_space(12.);
                let mode_selector = egui::ComboBox::from_id_salt("append_mode").selected_text(self.append_mode.label()).width(300.).show_ui(ui, |ui| {
                    for mode in [AppendMode::AfterSuccess, AppendMode::Pipe, AppendMode::File] {
                        track(&mut self.qa_rects, match mode {AppendMode::AfterSuccess=>"append_and",AppendMode::Pipe=>"append_pipe",AppendMode::File=>"append_file"}, ui.selectable_value(&mut self.append_mode, mode, mode.label()));
                    }
                });
                track(&mut self.qa_rects, "append_mode", mode_selector.response);
                ui.label(theme::help(match self.append_mode {
                    AppendMode::AfterSuccess=>"Run a fresh shell command only if the original exits successfully. The original is never rerun.",
                    AppendMode::Pipe=>"Send the original's captured terminal text to a fresh command as stdin after it finishes, even if it fails. stdout and stderr are combined; this is not a live or binary-clean pipe.",
                    AppendMode::File=>"Append captured terminal text to this file after the original finishes, even if it fails. Existing file contents are preserved. Relative paths use the source command's directory.",
                }));
                ui.add_space(10.);
                ui.label(if self.append_mode==AppendMode::File {"File path"} else {"Command to append"});
                let input = track(&mut self.qa_rects, "append_target", ui.add(egui::TextEdit::multiline(&mut self.append_target).id_salt("append_target").font(egui::TextStyle::Monospace).desired_width(f32::INFINITY).desired_rows(3).hint_text(theme::hint(if self.append_mode==AppendMode::File {"logs/search-results.txt"} else {"For example: grep -i error"}))));
                if self.append_focus && ui.is_enabled() && !ui.is_sizing_pass() {input.request_focus();self.append_focus=false;ctx.request_repaint();}
                ui.label(theme::help("Retains terminal text, up to 1 MiB. New commands use a fresh source shell; interactive aliases and unexported variables are not copied."));
                if let Some(error)=&self.append_error {ui.label(RichText::new(error).color(DANGER));}

                if pending {
                    ui.label(theme::help("An action is already queued for this command. Add another step from its resulting tab."));

                }
                });
                if pending {cancel_queued=track(&mut self.qa_rects,"append_cancel_queued",ui.button("Cancel queued action")).clicked();}
                ui.add_space(12.);
                ui.horizontal(|ui| {
                    close |= ui.button("Cancel").clicked();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui| {
                        submit=track(&mut self.qa_rects,"append_submit",ui.add_enabled(self.append_source.is_some() && !pending, theme::primary(if self.append_mode==AppendMode::File {"Append to file"} else {"Append command"}))).clicked();
                    });
                });
            });
            if cancel_queued && let Some((_, source)) = &self.append_source {
                self.followups
                    .retain(|(_, queued)| !std::sync::Arc::ptr_eq(source, &queued.source));
                self.append_notice = Some(("Queued append cancelled".into(), Instant::now()));
            }
            if submit {
                match self.queue_append() {
                    Ok(()) => self.append_open = false,
                    Err(error) => self.append_error = Some(format!("{error:#}")),
                }
            }
            if close || modal.should_close() {
                self.append_open = false;
            }
        }
        if let Some(message) = self.error.clone() {
            let mut close = false;
            let modal = theme::dialog(ctx, "error_dialog").show(ctx, |ui| {
                ui.set_width(width.min(450.));
                close = theme::heading(ui, "Unable to complete action");
                ui.label(message);
                ui.add_space(16.);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close |= ui.add(theme::primary("Dismiss")).clicked();
                });
            });
            if close || modal.should_close() {
                self.error = None;
            }
        }
    }
    fn terminal(&mut self, ctx: &egui::Context) {
        let modal = self.modal_open();
        let alpha = (self.config.appearance.opacity * 255.) as u8;
        let (background, foreground) = self.config.terminal_colors();
        let fill =
            Color32::from_rgba_unmultiplied(background[0], background[1], background[2], alpha);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(fill).inner_margin(egui::Margin {
                left: self.config.appearance.padding.horizontal,
                right: self.config.appearance.padding.horizontal,
                top: self.config.appearance.padding.vertical,
                bottom: self.config.appearance.padding.vertical.saturating_add(6),
            }))
            .show(ctx, |ui| {
                if self.panes.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space((ui.available_height() * 0.35).max(40.));
                        ui.label(RichText::new("No open terminals").size(20.).color(INK));
                        ui.add_space(15.);
                        if ui.add(theme::primary("New terminal")).clicked() {
                            self.open_shell(ctx);
                        }
                    });
                    return;
                }
                let p = &mut self.panes[self.active];
                {
                    let state = p.session.state.lock().unwrap();
                    if state.managed {
                        egui::Frame::NONE
                            .fill(CHROME)
                            .corner_radius(5)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                if let Some(actions) = self.qa_rects.get("action_panel")
                                    && ui.max_rect().top() < actions.bottom()
                                {
                                    ui.set_max_width(
                                        (actions.left() - ui.max_rect().left() - 12.)
                                            .min(ui.available_width())
                                            .max(80.),
                                    );
                                }
                                ui.horizontal(|ui| {
                                    let width = (ui.available_width() - 70.).max(80.);
                                    ui.add_sized(
                                        [width, 22.],
                                        egui::Label::new(
                                            RichText::new(&state.command)
                                                .monospace()
                                                .size(12.)
                                                .color(MUTED),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&state.command);
                                    if state.running
                                        && track(
                                            &mut self.qa_rects,
                                            "stop_run",
                                            ui.add(
                                                egui::Button::new(
                                                    RichText::new("Stop").color(DANGER),
                                                )
                                                .frame(false),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        p.session.stop();
                                    }
                                });
                                if let Some(reason) = &state.stop_reason {
                                    ui.label(RichText::new(reason).small().color(MUTED));
                                }
                            });
                        ui.add_space(10.);
                    }
                }
                let attention = p.session.state.lock().unwrap().attention.clone();
                if let Some(message) = attention {
                    let (title, help) = if message.contains("fingerprint") {
                        (
                            "Fingerprint prompt",
                            "Use the fingerprint reader to continue.",
                        )
                    } else if message.contains("password") {
                        (
                            "Password prompt",
                            "Enter your password in the terminal below.",
                        )
                    } else if message.contains("confirmation") {
                        (
                            "Confirmation prompt",
                            "Review the question in the terminal below.",
                        )
                    } else {
                        ("Input requested", "Check the program's prompt to continue.")
                    };
                    let banner = egui::Frame::NONE
                        .fill(Color32::from_rgb(43, 38, 29))
                        .corner_radius(5)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let (indicator, _) =
                                    ui.allocate_exact_size(Vec2::new(12., 28.), Sense::hover());
                                ui.painter().circle_filled(indicator.center(), 3., WARNING);
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(title).strong().color(WARNING));
                                    ui.label(RichText::new(help).small().color(MUTED));
                                });
                            });
                        });
                    let rect = banner.response.rect;
                    ui.painter().line_segment(
                        [
                            rect.left_top() + Vec2::new(0., 8.),
                            rect.left_bottom() - Vec2::new(0., 8.),
                        ],
                        Stroke::new(2.0_f32, WARNING.gamma_multiply(0.6)),
                    );
                    ui.add_space(12.);
                }
                let font = FontId::monospace(self.config.appearance.font_size);
                let cell = ui
                    .fonts(|f| {
                        Vec2::new(
                            f.glyph_width(&font, 'M'),
                            f.row_height(&font) * self.config.appearance.line_spacing,
                        )
                    })
                    .max(Vec2::new(1., 1.));
                let available = ui.available_size();
                let cols = (available.x / cell.x).floor().max(2.) as u16;
                let rows = (available.y / cell.y).floor().max(2.) as u16;
                // The kernel's winsize pixel fields describe the whole text
                // area. Clients such as the preview can recover the cell aspect.
                let scale = ctx.pixels_per_point();
                let pixel_width = (f32::from(cols) * cell.x * scale).round() as u16;
                let pixel_height = (f32::from(rows) * cell.y * scale).round() as u16;
                let grid_size = (rows, cols, pixel_width, pixel_height);
                if p.last_size != grid_size {
                    p.session
                        .resize_with_pixels(rows, cols, pixel_width, pixel_height);
                    p.last_size = grid_size;
                }
                let (rect, _) = ui.allocate_exact_size(
                    Vec2::new(cols as f32 * cell.x, rows as f32 * cell.y),
                    Sense::hover(),
                );
                let response = ui.interact(
                    rect,
                    terminal_input_id(p.session.id),
                    Sense::click_and_drag(),
                );
                self.qa_rects.insert("terminal".into(), rect);
                self.qa_rects
                    .insert("terminal_cell".into(), Rect::from_min_size(rect.min, cell));
                let mode = *p.session.state.lock().unwrap().terminal.mode();
                let mut painter = ui.painter_at(rect);
                painter.multiply_opacity(0.65 + 0.35 * p.visibility);
                let point = |pos: Pos2| -> (usize, usize) {
                    (
                        ((pos.y - rect.top()) / cell.y)
                            .floor()
                            .clamp(0., rows.saturating_sub(1) as f32)
                            as usize,
                        ((pos.x - rect.left()) / cell.x)
                            .floor()
                            .clamp(0., cols.saturating_sub(1) as f32)
                            as usize,
                    )
                };
                if !modal && !ctx.memory(|memory| memory.any_popup_open()) {
                    focus_terminal(ctx, response.id);
                }
                let mouse_mode = mode.intersects(TermMode::MOUSE_MODE)
                    && !ctx.input(|i| i.modifiers.shift)
                    && !modal;
                if response.clicked() {
                    if !modal {
                        focus_terminal(ctx, response.id);
                    }
                    if !modal
                        && !mouse_mode
                        && response.double_clicked()
                        && let Some(pos) = response.interact_pointer_pos()
                    {
                        p.session.select_word(point(pos));
                    } else {
                        p.session.clear_selection();
                    }
                    self.last_interaction = Instant::now();
                }
                if !modal
                    && !mouse_mode
                    && response.drag_started()
                    && let Some(pos) = ctx.input(|i| i.pointer.press_origin())
                {
                    let a = point(pos);
                    p.session.begin_selection(a);
                }
                if mouse_mode {
                    for event in ctx.input(|i| i.events.clone()) {
                        match event {
                            egui::Event::PointerButton {
                                pos,
                                button,
                                pressed,
                                modifiers,
                            } if rect.contains(pos) || (!pressed && p.mouse_down.is_some()) => {
                                let button = match button {
                                    egui::PointerButton::Primary => 0,
                                    egui::PointerButton::Middle => 1,
                                    egui::PointerButton::Secondary => 2,
                                    _ => continue,
                                };
                                let (row, col) = point(pos);
                                let bits = button
                                    + 4 * u8::from(modifiers.shift)
                                    + 8 * u8::from(modifiers.alt)
                                    + 16 * u8::from(modifiers.ctrl);
                                let _ = p.session.write(mouse_bytes(bits, row, col, pressed, mode));
                                p.mouse_down = if pressed { Some(button) } else { None };
                            }
                            egui::Event::PointerMoved(pos)
                                if rect.contains(pos)
                                    && (mode.contains(TermMode::MOUSE_MOTION)
                                        || (mode.contains(TermMode::MOUSE_DRAG)
                                            && p.mouse_down.is_some())) =>
                            {
                                let (row, col) = point(pos);
                                let _ = p.session.write(mouse_bytes(
                                    32 + p.mouse_down.unwrap_or(3),
                                    row,
                                    col,
                                    true,
                                    mode,
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                if !modal && response.hovered() {
                    let scroll = ctx.input(|i| {
                        i.smooth_scroll_delta.y * self.config.scrolling.wheel_multiplier
                    });
                    if !mouse_mode && !mode.contains(TermMode::ALT_SCREEN) {
                        let lines = scroll_lines(&mut p.scroll_pixels, scroll, cell.y);
                        if lines != 0 {
                            p.session.scroll(lines);
                            ctx.request_repaint();
                        }
                    } else if scroll.abs() > 0.1 {
                        p.scroll_pixels = 0.;
                        if mouse_mode {
                            if let Some(pos) = response.hover_pos() {
                                let (row, col) = point(pos);
                                let _ = p.session.write(mouse_bytes(
                                    if scroll > 0. { 64 } else { 65 },
                                    row,
                                    col,
                                    true,
                                    mode,
                                ));
                            }
                        } else if mode.contains(TermMode::ALT_SCREEN) {
                            let key = if scroll > 0. {
                                Key::ArrowUp
                            } else {
                                Key::ArrowDown
                            };
                            if let Some(bytes) = key_bytes(key, egui::Modifiers::NONE, mode) {
                                for _ in 0..((scroll.abs() / cell.y).ceil() as usize).min(10) {
                                    let _ = p.session.write(bytes.clone());
                                }
                            }
                        }
                    }
                }
                if !modal
                    && !mouse_mode
                    && (response.dragged() || response.drag_stopped())
                    && let Some(pos) = response.interact_pointer_pos()
                {
                    // Continue selecting beyond the viewport, including when the
                    // pointer stays still while the wheel or edge scrolls history.
                    let direction = if pos.y < rect.top() {
                        1
                    } else if pos.y > rect.bottom() {
                        -1
                    } else {
                        0
                    };
                    if response.dragged() && direction != 0 && !mode.contains(TermMode::ALT_SCREEN)
                    {
                        if p.selection_scroll_at.elapsed() >= Duration::from_millis(40) {
                            p.session.scroll(direction * 3);
                            p.selection_scroll_at = Instant::now();
                        }
                        ctx.request_repaint_after(Duration::from_millis(40));
                    } else {
                        p.selection_scroll_at = Instant::now();
                    }
                    p.session.extend_selection(point(pos));
                }
                // Input may have changed both the display offset and selection.
                let view = p.session.snapshot_with_colors(foreground, background);
                // Cell backgrounds must be below the selection, including SGR
                // backgrounds and inverse video used by prompts and full-screen apps.
                for c in &view.cells {
                    if let Some(bg) = c.bg {
                        let pos =
                            rect.min + Vec2::new(c.col as f32 * cell.x, c.row as f32 * cell.y);
                        let width = cell.x * if c.wide { 2. } else { 1. };
                        painter.rect_filled(
                            Rect::from_min_size(pos, Vec2::new(width, cell.y)),
                            0.,
                            Color32::from_rgb(bg[0], bg[1], bg[2]),
                        );
                    }
                }
                if let Some(selection) = view.selection {
                    for row in 0..rows as usize {
                        let line = alacritty_terminal::index::Line(row as i32 - view.offset as i32);
                        if line < selection.start.line || line > selection.end.line {
                            continue;
                        }
                        let start = if line == selection.start.line {
                            selection.start.column.0
                        } else {
                            0
                        }
                        .min(cols as usize);
                        let end = if line == selection.end.line {
                            selection.end.column.0 + 1
                        } else {
                            cols as usize
                        }
                        .min(cols as usize);
                        if start >= end {
                            continue;
                        }
                        painter.rect_filled(
                            Rect::from_min_size(
                                rect.min + Vec2::new(start as f32 * cell.x, row as f32 * cell.y),
                                Vec2::new((end - start) as f32 * cell.x, cell.y),
                            ),
                            0.,
                            Color32::from_rgb(37, 65, 79),
                        );
                    }
                }
                for c in &view.cells {
                    let pos = rect.min + Vec2::new(c.col as f32 * cell.x, c.row as f32 * cell.y);
                    let width = cell.x * if c.wide { 2. } else { 1. };
                    let color = Color32::from_rgb(c.fg[0], c.fg[1], c.fg[2]);
                    if let Some((top, height)) = match c.text.as_str() {
                        "▀" => Some((0., cell.y * 0.5)),
                        "▄" => Some((cell.y * 0.5, cell.y * 0.5)),
                        "█" => Some((0., cell.y)),
                        _ => None,
                    } {
                        painter.rect_filled(
                            Rect::from_min_size(pos + Vec2::new(0., top), Vec2::new(width, height)),
                            0.,
                            color,
                        );
                    } else if let Some(icon_font) =
                        theme::terminal_icon_font(ctx, &c.text, Vec2::new(width, cell.y))
                    {
                        let galley = painter.layout_no_wrap(c.text.clone(), icon_font, color);
                        let offset =
                            (Vec2::new(width, cell.y) - galley.size()).max(Vec2::ZERO) * 0.5;
                        painter
                            .with_clip_rect(
                                Rect::from_min_size(pos, Vec2::new(width, cell.y)).intersect(rect),
                            )
                            .galley(pos + offset, galley, color);
                    } else {
                        painter.text(pos, Align2::LEFT_TOP, &c.text, font.clone(), color);
                    }
                    if c.underline {
                        painter.line_segment(
                            [
                                pos + Vec2::new(0., cell.y - 2.),
                                pos + Vec2::new(width, cell.y - 2.),
                            ],
                            Stroke::new(1_f32, color),
                        );
                    }
                    if c.strike {
                        painter.line_segment(
                            [
                                pos + Vec2::new(0., cell.y * 0.55),
                                pos + Vec2::new(width, cell.y * 0.55),
                            ],
                            Stroke::new(1_f32, color),
                        );
                    }
                }
                let cursor_index = view.cursor.0.max(0) as usize * view.cols + view.cursor.1;
                if view.cursor.0 >= 0
                    && view.cursor.0 < rows as i32
                    && view.offset == 0
                    && p.session.is_running()
                {
                    let grid = CursorGrid {
                        bounds: rect,
                        cell,
                        alternate: view.mode.contains(TermMode::ALT_SCREEN),
                        viewport: ctx.screen_rect().size(),
                        scale,
                    };
                    let pos = grid.position(view.cursor);
                    let shape = match self.config.cursor.shape.as_str() {
                        "beam" => CursorShape::Beam,
                        "block" => CursorShape::Block,
                        "underline" => CursorShape::Underline,
                        _ => view.cursor_shape,
                    };
                    let cursor_rect = match shape {
                        CursorShape::Beam => Rect::from_min_size(pos, Vec2::new(2., cell.y)),
                        CursorShape::Underline => Rect::from_min_size(
                            pos + Vec2::new(0., cell.y - 2.),
                            Vec2::new(cell.x, 2.),
                        ),
                        _ => Rect::from_min_size(pos, cell),
                    };
                    let shown =
                        view.mode.contains(TermMode::SHOW_CURSOR) && shape != CursorShape::Hidden;
                    if self.config.cursor.animation
                        && self.config.cursor.trail_delay_ms > 0
                        && self.config.graphics.animations
                        && !self.config.graphics.reduced_motion
                        && (shown || p.cursor_motion.is_some())
                    {
                        let time = ctx.input(|i| i.time);
                        let motion = p
                            .cursor_motion
                            .get_or_insert_with(|| CursorMotion::new(grid, cursor_rect, time));
                        if motion.grid != grid {
                            *motion = CursorMotion::new(grid, cursor_rect, time);
                        }
                        if let Some(delay) = motion.update(
                            cursor_rect,
                            cursor_index,
                            shown,
                            time,
                            time - view.cursor_age.as_secs_f64(),
                            &self.config.cursor,
                        ) {
                            ctx.request_repaint_after(delay);
                        }
                        motion.paint(&painter, CURSOR);
                    } else {
                        p.cursor_motion = None;
                    }
                    if shown {
                        if !self.config.cursor.blink
                            || self.last_interaction.elapsed().as_millis() % 1000 < 650
                        {
                            painter.rect_filled(
                                cursor_rect,
                                0.,
                                CURSOR.gamma_multiply(if matches!(shape, CursorShape::Block) {
                                    0.55
                                } else {
                                    0.9
                                }),
                            );
                        }
                        if self.config.cursor.blink {
                            ctx.request_repaint_after(Duration::from_millis(350));
                        }
                    }
                } else {
                    p.cursor_motion = None;
                }
                if !modal && !ctx.memory(|memory| memory.any_popup_open()) && response.has_focus() {
                    let events = terminal_events(ctx.input(|i| i.events.clone()));
                    let time = ctx.input(|i| i.time);
                    let mut send_input = |bytes: Vec<u8>, space: bool| {
                        if p.session.write(bytes).is_ok()
                            && let Some(motion) = &mut p.cursor_motion
                        {
                            motion.note_input(cursor_index, space, time);
                        }
                    };
                    for event in events {
                        match event {
                            egui::Event::Copy => {
                                if let Some(text) = p.session.selection_text() {
                                    ctx.copy_text(text);
                                }
                            }
                            egui::Event::Paste(text) => {
                                send_input(paste(&text, view.mode), false);
                                self.last_interaction = Instant::now();
                            }
                            egui::Event::Text(text) => {
                                let space = text == " ";
                                send_input(text.into_bytes(), space);
                                self.last_interaction = Instant::now();
                            }
                            egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                ..
                            } => {
                                if modifiers.ctrl && modifiers.shift && key == Key::C {
                                    if let Some(text) = p.session.selection_text() {
                                        ctx.copy_text(text);
                                    }
                                    continue;
                                }
                                if let Some(bytes) = key_bytes(key, modifiers, view.mode) {
                                    send_input(bytes, false);
                                    self.last_interaction = Instant::now();
                                }
                            }
                            egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                                send_input(text.into_bytes(), false);
                            }
                            egui::Event::WindowFocused(focused)
                                if view.mode.contains(TermMode::FOCUS_IN_OUT) =>
                            {
                                let _ = p.session.write(if focused {
                                    b"\x1b[I".to_vec()
                                } else {
                                    b"\x1b[O".to_vec()
                                });
                            }
                            _ => {}
                        }
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::IMEAllowed(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::IMERect(Rect::from_min_size(
                        rect.min
                            + Vec2::new(
                                view.cursor.1 as f32 * cell.x,
                                view.cursor.0 as f32 * cell.y,
                            ),
                        cell,
                    )));
                }
                if p.session.is_running() {
                    ctx.request_repaint_after(Duration::from_secs(1));
                }
            });
    }
}
impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0., 0., 0., 0.]
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.refresh_config(ctx);
        self.qa_rects.clear();
        // Sample targets before actions that can spend time launching or reaping
        // a shell. Their changes start animating on the next, freshly timed frame.
        let reveal = ctx.animate_value_with_time(
            egui::Id::new("multiple_terminal_tabs"),
            f32::from(match self.config.tabs.show.as_str() {
                "always" => true,
                "never" => false,
                _ => self.panes.len() > 1,
            }),
            self.config.animation_duration(),
        );
        for (index, pane) in self.panes.iter_mut().enumerate() {
            pane.visibility = ctx.animate_value_with_time(
                egui::Id::new(("pane_visible", pane.session.id)),
                f32::from(index == self.active),
                self.config.animation_duration(),
            );
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_approved {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.request_close(CloseTarget::Window, ctx);
        }
        self.poll();
        for activation in self.notifications.activations.try_iter() {
            let Some(index) = self.panes.iter().position(|pane| {
                let state = pane.session.state.lock().unwrap();
                self.config.notifications.activate_on_click
                    && pane.session.id == activation.session
                    && state.run_id == activation.run
                    && (state.attention.is_some() || pane.completed_notice == Some(activation.run))
            }) else {
                continue;
            };
            if let Some(log) = &mut self.event_log {
                let _ = writeln!(
                    log,
                    "{}",
                    serde_json::json!({"notification_activation":{"pane":index,"session":activation.session}})
                );
            }
            self.active = index;
            self.scroll_active_tab = true;
            self.run_open = false;
            self.append_open = false;
            self.settings = false;
            self.history_open = false;
            self.ssh.open = false;
            self.close_request = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            let _ = crate::window_activation::activate(frame, activation.token.as_deref());
            focus_terminal(ctx, terminal_input_id(activation.session));
            ctx.request_repaint();
        }
        if !self.options.hold
            && let Some(id) = self.startup_command
            && self
                .panes
                .iter()
                .any(|pane| pane.session.id == id && !pane.session.state.lock().unwrap().running)
        {
            self.startup_command = None;
            let target = if self.panes.len() == 1 {
                CloseTarget::Window
            } else {
                CloseTarget::Tab(id)
            };
            self.request_close(target, ctx);
        }
        self.poll_followups(ctx);
        if self.options.demo
            && self.started.elapsed() > Duration::from_millis(600)
            && let Some(pane) = self.panes.first()
            && pane.session.state.lock().unwrap().at_prompt
        {
            let cmd = "printf '\\033[2J\\033[H'; pwd; printf '\\n'; ls --color=always\n";
            let _ = pane.session.write(cmd.as_bytes().to_vec());
            self.options.demo = false;
        }
        self.shortcuts(ctx);
        if !self.modal_open()
            && !ctx.memory(|memory| memory.any_popup_open())
            && let Some(pane) = self.panes.get(self.active)
        {
            // Reclaim focus before toolbar widgets can consume Enter/Space. Dialogs
            // retain their own focus and normal Tab navigation while they are open.
            focus_terminal(ctx, terminal_input_id(pane.session.id));
        }
        self.toolbar(ctx, reveal);
        let monitor_pane = self
            .panes
            .get_mut(self.active)
            .filter(|pane| pane.resource_sidebar);
        self.monitor.update(
            ctx,
            monitor_pane.as_ref().map(|pane| &pane.session),
            &self.config.resource_monitor,
        );
        if let Some(pane) = monitor_pane {
            let toolbar_bottom = self
                .qa_rects
                .get("action_panel")
                .map_or(0., |rect| rect.bottom());
            let (response, close) = Sidebar::show(
                ctx,
                pane.session.id,
                self.monitor.data(),
                toolbar_bottom,
                &self.config.resource_monitor,
                self.config.terminal_colors(),
            );
            self.qa_rects.insert("resource_monitor".into(), response);
            if close {
                pane.resource_sidebar = false;
                self.monitor
                    .update(ctx, None, &self.config.resource_monitor);
                ctx.request_repaint();
            }
        }
        for (index, pane) in self.panes.iter_mut().enumerate() {
            if index != self.active {
                pane.cursor_motion = None;
            }
        }
        self.terminal(ctx);
        self.dialogs(ctx);
        // egui keeps modal layers and hit-test data from the previous pass.
        // After dismissal, render through their removal even if the child is
        // silent; otherwise the next click can hit an invisible modal backdrop.
        if !self.modal_open() && ctx.memory(|memory| memory.top_modal_layer().is_some()) {
            ctx.request_repaint();
        }
        if let Some((message, since)) = self.append_notice.clone() {
            if since.elapsed() < Duration::from_secs(6) {
                let mut dismiss = false;
                egui::Area::new("append_notice".into())
                    .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-18., -40.))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.set_max_width((ctx.screen_rect().width() - 70.).min(600.));
                            ui.horizontal_wrapped(|ui| {
                                track(&mut self.qa_rects, "append_notice", ui.label(&message));
                                dismiss = theme::icon_button(ui, Icon::Close, "Dismiss message")
                                    .clicked();
                            });
                        });
                    });
                if dismiss {
                    self.append_notice = None;
                } else {
                    ctx.request_repaint_after(
                        Duration::from_secs(6).saturating_sub(since.elapsed()),
                    );
                }
            } else {
                self.append_notice = None;
            }
        }
        if self.options.qa {
            let rects: std::collections::BTreeMap<_, _> = self
                .qa_rects
                .iter()
                .map(|(name, r)| (name.clone(), [r.min.x, r.min.y, r.max.x, r.max.y]))
                .collect();
            let value = serde_json::json!({"ui":rects,"scale":ctx.pixels_per_point(),
                "run_command":self.form.command,"run_timeout":self.form.timeout,"active_tab":self.active,
                "preferences":{"theme":self.config.appearance.theme,"font_size":self.config.appearance.font_size,"tab_show":self.config.tabs.show,"new_tab_binding":self.config.keybindings.new_tab,"profile":self.config.active_profile,"config_error":self.error},
                "tabs":self.panes.iter().map(|pane| &pane.label).collect::<Vec<_>>(),
                "terminal_view":self.panes.get(self.active).map(|pane| {
                    let view=pane.session.snapshot();
                    serde_json::json!({"offset":view.offset,"rows":view.rows,"cols":view.cols,
                        "selection":view.selection.map(|s|[[s.start.line.0,s.start.column.0 as i32],[s.end.line.0,s.end.column.0 as i32]]),
                        "mouse_reporting":view.mode.intersects(TermMode::MOUSE_MODE)})
                }),
                "resource_monitor":self.monitor.qa_snapshot(),
                "pane_transition":self.panes.get(self.active).map(|pane| pane.visibility)})
            .to_string();
            if value != self.last_qa {
                if let Some(log) = &mut self.event_log {
                    let _ = writeln!(log, "{value}");
                }
                self.last_qa = value;
            }
        }
        for event in ctx.input(|i| i.events.clone()) {
            if let egui::Event::Screenshot { image, .. } = event
                && let Some(path) = &self.options.screenshot
            {
                let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                let _ = image::save_buffer(
                    path,
                    &bytes,
                    image.width() as u32,
                    image.height() as u32,
                    image::ColorType::Rgba8,
                );
            }
        }
        if self.options.screenshot.is_some()
            && !self.screenshot_requested
            && !self.options.demo
            && self.started.elapsed() > Duration::from_millis(3500)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            self.screenshot_requested = true;
        }
        if self.options.screenshot.is_some() && !self.screenshot_requested {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if let Some(duration) = self.options.exit_after {
            if self.started.elapsed() >= duration {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }
}

fn glass_text_button(ui: &mut egui::Ui, label: &str, width: f32) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(13.).color(INK))
            .min_size(Vec2::new(width, 30.))
            .corner_radius(8),
    )
}

fn glass_icon_button(ui: &mut egui::Ui, kind: Icon, tooltip: &str) -> egui::Response {
    let response = ui
        .add(
            egui::Button::new("")
                .min_size(Vec2::splat(30.))
                .corner_radius(8),
        )
        .on_hover_text(tooltip);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), tooltip)
    });
    theme::icon(
        ui,
        response.rect,
        kind,
        if response.hovered() { INK } else { MUTED },
    );
    response
}

fn terminal_input_id(session: u64) -> egui::Id {
    egui::Id::new(("terminal_input", session))
}

fn tab_title_job(label: &str, width: f32, color: Color32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple_singleline(
        label.to_owned(),
        FontId::proportional(13.),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(width);
    job
}

fn command_label(command: &str) -> Option<String> {
    let label = command
        .trim()
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect::<String>();
    (!label.is_empty()).then_some(label)
}

fn scroll_lines(pending_pixels: &mut f32, delta: f32, line_height: f32) -> i32 {
    // egui spreads wheel input across frames. Keep sub-cell motion instead of
    // rounding each frame to zero, including the tiny final smoothing samples.
    *pending_pixels += delta;
    let lines = (*pending_pixels / line_height).trunc() as i32;
    *pending_pixels -= lines as f32 * line_height;
    lines
}

fn focus_terminal(ctx: &egui::Context, id: egui::Id) {
    let changed = ctx.memory_mut(|memory| {
        let changed = memory.focused() != Some(id);
        if changed {
            memory.request_focus(id);
        }
        memory.set_focus_lock_filter(
            id,
            egui::EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        );
        changed
    });
    if changed {
        // egui installs a focus filter once the widget also had focus last frame.
        ctx.request_repaint();
    }
}

pub(crate) fn track(
    rects: &mut std::collections::BTreeMap<String, Rect>,
    name: &str,
    response: egui::Response,
) -> egui::Response {
    rects.insert(name.into(), response.rect);
    response
}

pub fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    let clean = text.replace('\x1b', "");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        clean.replace(['\r', '\n'], " ").into_bytes()
    }
}
// The patched winit bridge supplies a clipboard event immediately before the
// corresponding key press. Only terminal input bypasses those clipboard events;
// modal text fields keep egui's normal copy/cut/paste behavior.
fn terminal_events(events: Vec<egui::Event>) -> Vec<egui::Event> {
    let mut events = events.into_iter().peekable();
    let mut terminal = Vec::new();
    while let Some(event) = events.next() {
        // A Meta-letter is a terminal command (Fish uses Meta-B/F for
        // word movement). The window backend may also report its typed letter.
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = &event
            && modifiers.alt
            && !modifiers.ctrl
            && !modifiers.command
            && !modifiers.mac_cmd
            && (Key::A..=Key::Z).contains(key)
        {
            let letter = key.name();
            let text = match events.peek() {
                Some(egui::Event::Text(text)) if text.eq_ignore_ascii_case(letter) => {
                    let text = text.clone();
                    events.next();
                    Some(text)
                }
                // Preserve characters produced by an alternate keyboard layout.
                Some(egui::Event::Text(_)) => None,
                _ if modifiers.shift => Some(letter.to_owned()),
                _ => Some(letter.to_ascii_lowercase()),
            };
            if let Some(text) = text {
                terminal.push(egui::Event::Text(format!("\x1b{text}")));
                continue;
            }
        }
        let clipboard_shortcut = match (&event, events.peek()) {
            (
                egui::Event::Copy,
                Some(egui::Event::Key {
                    key: Key::C,
                    pressed: true,
                    modifiers,
                    ..
                }),
            )
            | (
                egui::Event::Cut,
                Some(egui::Event::Key {
                    key: Key::X,
                    pressed: true,
                    modifiers,
                    ..
                }),
            ) => modifiers.ctrl,
            (
                egui::Event::Paste(_),
                Some(egui::Event::Key {
                    key: Key::V,
                    pressed: true,
                    modifiers,
                    ..
                }),
            ) => modifiers.ctrl && !modifiers.shift,
            _ => false,
        };
        if !clipboard_shortcut {
            terminal.push(event);
        }
    }
    terminal
}

pub fn key_bytes(key: Key, m: egui::Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    if m.ctrl && m.shift && matches!(key, Key::C | Key::V) {
        return None;
    }
    if m.ctrl {
        let c = match key {
            Key::A => 1,
            Key::B => 2,
            Key::C => 3,
            Key::D => 4,
            Key::E => 5,
            Key::F => 6,
            Key::G => 7,
            Key::H | Key::Backspace => 8,
            Key::I => 9,
            Key::J => 10,
            Key::K => 11,
            Key::L => 12,
            Key::M => 13,
            Key::N => 14,
            Key::O => 15,
            Key::P => 16,
            Key::Q => 17,
            Key::R => 18,
            Key::S => 19,
            Key::T => 20,
            Key::U => 21,
            Key::V => 22,
            Key::W => 23,
            Key::X => 24,
            Key::Y => 25,
            Key::Z => 26,
            Key::Space | Key::Num2 | Key::Backtick => 0,
            Key::OpenBracket | Key::OpenCurlyBracket | Key::Num3 => 27,
            Key::Backslash | Key::Pipe | Key::Num4 => 28,
            Key::CloseBracket | Key::CloseCurlyBracket | Key::Num5 => 29,
            Key::Num6 => 30,
            Key::Minus | Key::Num7 => 31,
            Key::Slash if !m.shift => 31,
            Key::Slash | Key::Questionmark | Key::Num8 => 127,
            _ => 255,
        };
        if c != 255 {
            return Some(if m.alt { vec![0x1b, c] } else { vec![c] });
        }
    }
    let app = mode.contains(TermMode::APP_CURSOR);
    let modifier = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl);
    let arrow = match key {
        Key::ArrowUp => Some('A'),
        Key::ArrowDown => Some('B'),
        Key::ArrowRight => Some('C'),
        Key::ArrowLeft => Some('D'),
        _ => None,
    };
    if let Some(a) = arrow {
        return Some(
            if modifier > 1 {
                format!("\x1b[1;{modifier}{a}")
            } else if app {
                format!("\x1bO{a}")
            } else {
                format!("\x1b[{a}")
            }
            .into_bytes(),
        );
    }
    let s = match key {
        Key::Enter => "\r",
        Key::Backspace => "\x7f",
        Key::Tab if m.shift => "\x1b[Z",
        Key::Tab => "\t",
        Key::Escape => "\x1b",
        Key::Home if app => "\x1bOH",
        Key::End if app => "\x1bOF",
        Key::Home => "\x1b[H",
        Key::End => "\x1b[F",
        Key::Insert => "\x1b[2~",
        Key::Delete => "\x1b[3~",
        Key::PageUp => "\x1b[5~",
        Key::PageDown => "\x1b[6~",
        Key::F1 => "\x1bOP",
        Key::F2 => "\x1bOQ",
        Key::F3 => "\x1bOR",
        Key::F4 => "\x1bOS",
        Key::F5 => "\x1b[15~",
        Key::F6 => "\x1b[17~",
        Key::F7 => "\x1b[18~",
        Key::F8 => "\x1b[19~",
        Key::F9 => "\x1b[20~",
        Key::F10 => "\x1b[21~",
        Key::F11 => "\x1b[23~",
        Key::F12 => "\x1b[24~",
        _ => return None,
    };
    Some(s.as_bytes().to_vec())
}

pub fn mouse_bytes(button: u8, row: usize, col: usize, pressed: bool, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::SGR_MOUSE) {
        format!(
            "\x1b[<{};{};{}{}",
            button,
            col + 1,
            row + 1,
            if pressed { 'M' } else { 'm' }
        )
        .into_bytes()
    } else {
        let code = if pressed { button } else { 3 };
        vec![
            0x1b,
            b'[',
            b'M',
            32 + code,
            33 + col.min(222) as u8,
            33 + row.min(222) as u8,
        ]
    }
}

fn config_stamp() -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(tide_terminal::config::config_path()).ok()?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hash);
    Some(hash.finish())
}
fn consume_binding(input: &mut egui::InputState, binding: &str) -> bool {
    let Ok((ctrl, shift, alt, name)) = tide_terminal::config::parse_binding(binding) else {
        return false;
    };
    let Some(key) = Key::from_name(&name) else {
        return false;
    };
    input.consume_key(
        egui::Modifiers {
            ctrl,
            shift,
            alt,
            ..Default::default()
        },
        key,
    )
}
fn configured_unit(unit: &str) -> DurationUnit {
    match unit {
        "minutes" => DurationUnit::Minutes,
        "hours" => DurationUnit::Hours,
        _ => DurationUnit::Seconds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_scroll_frames_accumulate_into_complete_lines() {
        let mut pending = 0.;
        let mut lines = 0;
        for _ in 0..128 {
            lines += scroll_lines(&mut pending, 0.125, 16.);
        }
        assert_eq!(lines, 1);
        assert_eq!(pending, 0.);
        for _ in 0..128 {
            lines += scroll_lines(&mut pending, -0.125, 16.);
        }
        assert_eq!(lines, 0);
        assert_eq!(pending, 0.);
    }

    #[test]
    fn scroll_remainders_cancel_when_direction_changes() {
        let mut pending = 0.;
        for delta in [8., 4., -3., -9.] {
            assert_eq!(scroll_lines(&mut pending, delta, 16.), 0);
        }
        assert_eq!(pending, 0.);
        assert_eq!(scroll_lines(&mut pending, -20., 16.), -1);
        assert_eq!(pending, -4.);
        assert_eq!(scroll_lines(&mut pending, 4., 16.), 0);
        assert_eq!(pending, 0.);
    }

    #[test]
    fn scroll_distance_does_not_depend_on_frame_chunking() {
        let mut pending = 0.;
        let whole = scroll_lines(&mut pending, 150., 16.);
        let rest = pending;
        pending = 0.;
        let split: i32 = (0..600)
            .map(|_| scroll_lines(&mut pending, 0.25, 16.))
            .sum();
        assert_eq!(whole, 9);
        assert_eq!(split, whole);
        assert_eq!(pending, rest);
    }

    #[test]
    fn long_unicode_tab_titles_fit_without_covering_the_close_button() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            for label in [
                "WWWWWWWWWWWWWWWWWWWWWWWW",
                "日本語の長いコマンドと引数 --option",
                "grep -i hello /a/very/long/path",
            ] {
                let galley = ctx.fonts(|fonts| fonts.layout_job(tab_title_job(label, 85., INK)));
                assert_eq!(galley.rows.len(), 1);
                assert!(galley.size().x <= 85.);
            }
        });
    }

    #[test]
    fn tab_command_labels_preserve_arguments_and_clean_control_characters() {
        assert_eq!(
            command_label("  grep -i 'hello world' file.txt\n"),
            Some("grep -i 'hello world' file.txt".into())
        );
        assert_eq!(
            command_label("printf a\n\tprintf b"),
            Some("printf a  printf b".into())
        );
        assert_eq!(
            command_label("日本語 --flag\x07"),
            Some("日本語 --flag".into())
        );
        assert_eq!(
            command_label("printf 'a   b'"),
            Some("printf 'a   b'".into())
        );
        assert_eq!(command_label(" \n\t"), None);
    }

    #[test]
    fn terminal_focus_survives_navigation_and_escape_across_frames() {
        let ctx = egui::Context::default();
        let id = terminal_input_id(42);
        let frame = |events| {
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    focus_terminal(ctx, id);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = ui.button("Another focusable control");
                        ui.interact(
                            Rect::from_min_size(Pos2::new(0., 40.), Vec2::splat(200.)),
                            id,
                            Sense::click_and_drag(),
                        );
                        focus_terminal(ctx, id);
                    });
                },
            );
            assert_eq!(ctx.memory(|memory| memory.focused()), Some(id));
        };
        frame(vec![]);
        frame(vec![]);
        for (key, modifiers) in [
            (Key::Tab, egui::Modifiers::NONE),
            (Key::Tab, egui::Modifiers::SHIFT),
            (Key::ArrowLeft, egui::Modifiers::NONE),
            (Key::ArrowRight, egui::Modifiers::NONE),
            (Key::ArrowUp, egui::Modifiers::NONE),
            (Key::ArrowDown, egui::Modifiers::NONE),
            (Key::Escape, egui::Modifiers::NONE),
        ] {
            frame(vec![egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            }]);
        }
    }

    #[test]
    fn run_durations_use_selected_units_and_preserve_explicit_durations() {
        for (value, unit, expected) in [
            ("30", DurationUnit::Seconds, Duration::from_secs(30)),
            ("0.7", DurationUnit::Seconds, Duration::from_millis(700)),
            ("2", DurationUnit::Minutes, Duration::from_secs(120)),
            ("1.5", DurationUnit::Hours, Duration::from_secs(5400)),
            ("500ms", DurationUnit::Hours, Duration::from_millis(500)),
            ("1m 30s", DurationUnit::Seconds, Duration::from_secs(90)),
        ] {
            assert_eq!(run_duration(value, unit).unwrap(), Some(expected));
        }
        assert_eq!(run_duration(" ", DurationUnit::Minutes).unwrap(), None);
        for invalid in ["0", "0s", "-1", "not a duration"] {
            assert!(run_duration(invalid, DurationUnit::Seconds).is_err());
        }
    }

    #[test]
    fn legacy_control_keys_and_clipboard_shortcuts_stay_separate() {
        let letters = [
            Key::A,
            Key::B,
            Key::C,
            Key::D,
            Key::E,
            Key::F,
            Key::G,
            Key::H,
            Key::I,
            Key::J,
            Key::K,
            Key::L,
            Key::M,
            Key::N,
            Key::O,
            Key::P,
            Key::Q,
            Key::R,
            Key::S,
            Key::T,
            Key::U,
            Key::V,
            Key::W,
            Key::X,
            Key::Y,
            Key::Z,
        ];
        for (index, key) in letters.into_iter().enumerate() {
            assert_eq!(
                key_bytes(key, egui::Modifiers::CTRL, TermMode::empty()),
                Some(vec![index as u8 + 1])
            );
        }
        for (key, shift, byte) in [
            (Key::Space, false, 0),
            (Key::Num2, true, 0),
            (Key::OpenBracket, false, 27),
            (Key::Backslash, false, 28),
            (Key::Pipe, true, 28),
            (Key::CloseBracket, false, 29),
            (Key::Num6, true, 30),
            (Key::Minus, true, 31),
            (Key::Slash, false, 31),
            (Key::Questionmark, true, 127),
            (Key::Num8, false, 127),
            (Key::Backspace, false, 8),
        ] {
            assert_eq!(
                key_bytes(
                    key,
                    egui::Modifiers {
                        ctrl: true,
                        shift,
                        ..Default::default()
                    },
                    TermMode::empty()
                ),
                Some(vec![byte]),
                "{key:?}"
            );
        }
        let event = |key, shift| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                shift,
                ..Default::default()
            },
        };
        for (clipboard, key, byte) in [
            (egui::Event::Copy, Key::C, 3),
            (egui::Event::Cut, Key::X, 24),
            (
                egui::Event::Paste("clipboard must not be typed".into()),
                Key::V,
                22,
            ),
        ] {
            let events = terminal_events(vec![clipboard, event(key, false)]);
            assert_eq!(events.len(), 1);
            assert_eq!(
                key_bytes(key, egui::Modifiers::CTRL, TermMode::empty()),
                Some(vec![byte])
            );
        }
        assert_eq!(
            terminal_events(vec![event(Key::V, false)]).len(),
            1,
            "An empty clipboard must still deliver Ctrl+V"
        );
        let shifted = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert!(key_bytes(Key::V, shifted, TermMode::empty()).is_none());
        assert!(key_bytes(Key::C, shifted, TermMode::empty()).is_none());
        let events = terminal_events(vec![
            egui::Event::Paste("pasted once".into()),
            event(Key::V, true),
        ]);
        assert!(matches!(&events[0], egui::Event::Paste(text) if text == "pasted once"));
        assert_eq!(terminal_events(vec![egui::Event::Copy]).len(), 1);
    }

    #[test]
    fn meta_word_keys_reach_the_terminal_once_with_or_without_a_text_event() {
        let alt = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::ALT,
        };
        for (key, letter) in [(Key::B, "b"), (Key::F, "f")] {
            for events in [
                vec![alt(key)],
                vec![alt(key), egui::Event::Text(letter.into())],
            ] {
                assert_eq!(
                    terminal_events(events),
                    [egui::Event::Text(format!("\x1b{letter}"))]
                );
            }
        }
        let layout_text = vec![alt(Key::Q), egui::Event::Text("@".into())];
        assert_eq!(terminal_events(layout_text.clone()), layout_text);
    }

    #[test]
    fn keyboard_obeys_terminal_modes_and_paste_cannot_execute_unbracketed_lines() {
        assert_eq!(
            key_bytes(Key::ArrowUp, egui::Modifiers::NONE, TermMode::APP_CURSOR).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            key_bytes(Key::C, egui::Modifiers::CTRL, TermMode::empty()).unwrap(),
            vec![3]
        );
        assert_eq!(paste("echo a\necho b", TermMode::empty()), b"echo a echo b");
        assert_eq!(
            paste("a\x1b[201~b", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a[201~b\x1b[201~"
        );
        assert_eq!(
            mouse_bytes(0, 4, 7, true, TermMode::SGR_MOUSE),
            b"\x1b[<0;8;5M"
        );
    }
}
