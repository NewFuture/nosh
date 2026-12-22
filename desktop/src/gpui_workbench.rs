use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use alacritty_terminal::grid::Scroll;
use alacritty_terminal::term::TermMode;
use gpui::{
    Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, FocusHandle,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollHandle,
    ScrollWheelEvent, ShapedLine, SharedString, TextRun, UTF16Selection, Window, canvas, div, fill,
    font, point, prelude::*, px, rgb, rgba, size,
};
use nosh_desktop::connections::{self, Connection, Settings};
use nosh_desktop::local_shell;
use nosh_desktop::terminal::{BackendSettings, PtyEvent, TerminalBackend};
use nosh_platform::tr;

use crate::gpui_input::{
    Action, CloseTarget, ConnectionButton, EditorTarget, InputState, PasteReview, SessionChoice,
    Surface,
};
use crate::gpui_search::OutputSearch;
use crate::gpui_terminal;

const CHROME: u32 = 0x171b23;
const SURFACE: u32 = 0x222730;
const RAISED: u32 = 0x2a303b;
const INPUT: u32 = 0x1a1e27;
const HOVER: u32 = 0x303947;
const INK: u32 = 0xe8ecf1;
const MUTED: u32 = 0xa1adbc;
const BORDER: u32 = 0x353d49;
const GREEN: u32 = 0x84d8bd;
const BLUE: u32 = 0x91b8ee;
const RED: u32 = 0xffa4ae;
const ERROR_SURFACE: u32 = 0x3c2730;

enum ButtonStyle {
    Standard,
    Primary,
    Danger,
}

#[derive(clap::Parser)]
#[command(about = "Native GPUI nosh workbench")]
pub struct Options {
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long, help = "Use an isolated desktop settings file")]
    settings: Option<PathBuf>,
}

enum SessionKind {
    Local,
    Ssh(Connection),
}

enum ProcessState {
    Running,
    Exited(i32),
    Closed,
}

impl ProcessState {
    fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    fn is_failure(&self) -> bool {
        matches!(self, Self::Exited(code) if *code != 0) || matches!(self, Self::Closed)
    }
}

struct Session {
    id: u64,
    title: String,
    kind: SessionKind,
    status: ProcessState,
    backend: TerminalBackend,
    error: String,
    search: OutputSearch,
}

impl Session {
    fn kind_label(&self) -> &'static str {
        match self.kind {
            SessionKind::Local => tr!("本地", "LOCAL"),
            SessionKind::Ssh(_) => "SSH",
        }
    }

    fn accent(&self) -> u32 {
        match self.kind {
            SessionKind::Local => GREEN,
            SessionKind::Ssh(_) => BLUE,
        }
    }

    fn identity(&self) -> String {
        match &self.kind {
            SessionKind::Local => tr!("这台电脑", "This computer").into(),
            SessionKind::Ssh(connection) => connection.target(),
        }
    }

    fn status_label(&self) -> String {
        match (&self.status, &self.kind) {
            (ProcessState::Running, SessionKind::Local) => {
                tr!("本地进程运行中", "Local process running").into()
            }
            (ProcessState::Running, SessionKind::Ssh(_)) => tr!(
                "OpenSSH 运行中，认证状态未知",
                "OpenSSH running / authentication unknown"
            )
            .into(),
            (ProcessState::Exited(code), _) => tr!(
                format!("已退出，退出码 {code}"),
                format!("Exited with code {code}")
            ),
            (ProcessState::Closed, _) => tr!("终端已关闭", "PTY closed").into(),
        }
    }

    fn status_color(&self) -> u32 {
        match self.status {
            ProcessState::Running => self.accent(),
            ProcessState::Exited(0) => MUTED,
            _ => RED,
        }
    }
}

pub struct Desktop {
    focus: FocusHandle,
    executable: Result<PathBuf, String>,
    cwd: Result<PathBuf, String>,
    settings: Settings,
    settings_path: Option<PathBuf>,
    sessions: Vec<Session>,
    active: usize,
    next_id: u64,
    sender: Sender<(u64, PtyEvent)>,
    events: Receiver<(u64, PtyEvent)>,
    wake: async_channel::Sender<()>,
    error: String,
    form_error: String,
    validate_destination: bool,
    notice: Option<(String, gpui::Task<()>)>,
    input: InputState,
    bounds: Bounds<Pixels>,
    cell: gpui::Size<Pixels>,
    selecting: bool,
    field_bounds: [Bounds<Pixels>; 7],
    field_layouts: [Option<ShapedLine>; 7],
    field_offsets: [Pixels; 7],
    connection_revision: u64,
    connections_visible: Option<bool>,
    tabs_scroll: ScrollHandle,
    reveal_active_tab: bool,
    viewport_width: Pixels,
    tabs_overflow: bool,
    new_session_bounds: Bounds<Pixels>,
}

impl Desktop {
    pub fn new(options: Options, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (sender, events) = mpsc::channel();
        let (wake, wakeups) = async_channel::bounded(1);
        let settings_path = options
            .settings
            .or_else(|| dirs::config_dir().map(|p| p.join("nosh").join("desktop-gpui.json")));
        let loaded = settings_path.as_ref().map_or_else(
            || {
                Err(tr!(
                    "找不到系统配置目录，无法保存。",
                    "No system configuration directory. Saving is disabled."
                )
                .into())
            },
            |p| Settings::load(p),
        );
        let (settings, error, settings_path) = match loaded {
            Ok(settings) => (settings, String::new(), settings_path),
            Err(error) => (Settings::default(), error, None),
        };
        let cwd = options
            .cwd
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)
            .and_then(|path| {
                if path.is_absolute() {
                    Ok(path)
                } else {
                    std::env::current_dir().map(|cwd| cwd.join(path))
                }
            })
            .and_then(|path| {
                if path.is_dir() {
                    Ok(path)
                } else {
                    Err(std::io::Error::other(tr!(
                        "启动路径不是目录",
                        "startup path is not a directory"
                    )))
                }
            })
            .map_err(|error| {
                tr!(
                    format!("无法打开启动目录：{error}"),
                    format!("Cannot open startup directory: {error}")
                )
            });
        let mut desktop = Self {
            focus: cx.focus_handle(),
            executable: std::env::current_exe().map_err(|error| error.to_string()),
            cwd,
            settings,
            settings_path,
            sessions: Vec::new(),
            active: 0,
            next_id: 1,
            sender,
            events,
            wake,
            error,
            form_error: String::new(),
            validate_destination: false,
            notice: None,
            input: InputState::default(),
            bounds: Bounds::default(),
            cell: size(px(9.), px(20.)),
            selecting: false,
            field_bounds: Default::default(),
            field_layouts: Default::default(),
            field_offsets: [px(0.); 7],
            connection_revision: 0,
            connections_visible: None,
            tabs_scroll: ScrollHandle::new(),
            reveal_active_tab: true,
            viewport_width: px(0.),
            tabs_overflow: false,
            new_session_bounds: Bounds::default(),
        };
        desktop.open_local(cx);
        window.focus(&desktop.focus);
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| {
                this.request_close(CloseTarget::Window, window, cx);
            })
            .is_err()
        });
        cx.spawn(async move |view, cx| {
            while wakeups.recv().await.is_ok() {
                if view
                    .update(cx, |this, cx| {
                        this.pump(cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                // Coalesce bursts without polling idle windows.
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
            }
        })
        .detach();
        desktop
    }

    fn show_notice(&mut self, message: String, cx: &mut Context<Self>) {
        let expiry = cx.spawn(async move |view, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = view.update(cx, |this, cx| {
                this.notice = None;
                cx.notify();
            });
        });
        self.notice = Some((message, expiry));
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        while let Ok((id, event)) = self.events.try_recv() {
            let Some(session) = self.sessions.iter_mut().find(|t| t.id == id) else {
                continue;
            };
            match event {
                PtyEvent::ChildExit(code) => session.status = ProcessState::Exited(code),
                PtyEvent::Exit if matches!(session.status, ProcessState::Running) => {
                    session.status = ProcessState::Closed
                }
                _ => {}
            }
        }
        if self.input.pasting.as_ref().is_some_and(|paste| {
            !self
                .sessions
                .iter()
                .any(|s| s.id == paste.target && s.status.is_running())
        }) {
            self.input.pasting = None;
            self.show_notice(
                tr!(
                    "目标会话已结束，已取消粘贴，未发送内容。",
                    "Paste cancelled: its target session ended. Nothing was sent."
                )
                .into(),
                cx,
            );
        }
    }

    fn open(
        &mut self,
        title: String,
        kind: SessionKind,
        settings: BackendSettings,
        just_saved: bool,
        cx: &mut Context<Self>,
    ) {
        if self.input.closing.is_some() || self.input.pasting.is_some() {
            return;
        }
        let wake = self.wake.clone();
        match TerminalBackend::with_wake(
            self.next_id,
            Arc::new(move || {
                // Full means a redraw is already pending; closed means the view is gone.
                let _ = wake.try_send(());
            }),
            self.sender.clone(),
            settings,
        ) {
            Ok(backend) => {
                self.notice = None;
                self.sessions.push(Session {
                    id: self.next_id,
                    title,
                    kind,
                    status: ProcessState::Running,
                    backend,
                    error: String::new(),
                    search: OutputSearch::default(),
                });
                self.next_id += 1;
                self.active = self.sessions.len() - 1;
                self.reveal_active_tab = true;
                self.input.set_surface(Surface::Terminal);
                self.selecting = false;
            }
            Err(error) if just_saved => self.report_error(tr!(
                format!("连接已保存，但无法启动终端：{error}"),
                format!("Connection saved, but the terminal could not start: {error}")
            )),
            Err(error) => self.report_error(tr!(
                format!("无法启动终端：{error}"),
                format!("Cannot start terminal: {error}")
            )),
        }
        cx.notify();
    }

    fn open_local(&mut self, cx: &mut Context<Self>) {
        match (&self.executable, &self.cwd) {
            (Ok(executable), Ok(cwd)) => match local_shell::backend(executable, cwd) {
                Ok(backend) => self.open(
                    format!("{} {}", tr!("本地", "Local"), self.next_id),
                    SessionKind::Local,
                    backend,
                    false,
                    cx,
                ),
                Err(error) => {
                    self.report_error(error);
                    cx.notify();
                }
            },
            (Err(error), _) | (_, Err(error)) => {
                self.error = error.clone();
                cx.notify();
            }
        }
    }

    fn open_ssh(&mut self, connection: Connection, save: bool, cx: &mut Context<Self>) {
        if self.input.closing.is_some() {
            return;
        }
        match connections::ssh_backend(&connection) {
            Ok(backend) => {
                if save && let Err(error) = self.save_connection(&connection) {
                    self.report_error(error);
                    cx.notify();
                    return;
                }
                self.open(
                    connection.name.clone(),
                    SessionKind::Ssh(connection),
                    backend,
                    save,
                    cx,
                );
            }
            Err(error) => {
                self.report_error(error);
                cx.notify();
            }
        }
    }

    fn persist_settings(&mut self, settings: Settings) -> Result<(), String> {
        let path = self.settings_path.as_ref().ok_or(tr!(
            "无法加载设置，已停用保存。仍可直接连接。",
            "Saving is disabled because settings could not be loaded. Connect without saving is still available.",
        ))?;
        settings.save(path)?;
        self.settings = settings;
        Ok(())
    }

    fn save_connection(&mut self, connection: &Connection) -> Result<(), String> {
        connection.validate()?;
        let mut settings = self.settings.clone();
        let index = upsert_connection(&mut settings, self.input.editing_connection, connection);
        self.persist_settings(settings)?;
        // A failed PTY launch leaves this form open for a retry.
        self.input.editing_connection = Some(index);
        Ok(())
    }

    fn submit_connection(&mut self, connect: bool, save: bool, cx: &mut Context<Self>) {
        if !self.input.connection_enabled() {
            return;
        }
        self.form_error.clear();
        self.validate_destination = true;
        let (host, port) = match self.input.destination() {
            Ok(destination) => destination,
            Err((field, _)) => {
                self.input.field = field;
                self.input.form_button = None;
                cx.notify();
                return;
            }
        };
        let fields = &self.input.fields;
        let connection = Connection {
            name: if fields[0].text.trim().is_empty() {
                Connection::default_name(host)
            } else {
                fields[0].text.trim().to_owned()
            },
            host: host.to_owned(),
            user: fields[2].text.clone(),
            port,
            identity: fields[4].text.clone(),
            jump: fields[5].text.clone(),
        };
        if connect {
            self.open_ssh(connection, save, cx);
        } else if let Err(error) = self.save_connection(&connection) {
            self.form_error = error;
        } else {
            self.show_notice(
                tr!(
                    format!("已保存「{}」，未发起连接。", connection.name),
                    format!("Saved {}. No connection was started.", connection.name)
                ),
                cx,
            );
            self.input.set_surface(self.workspace_surface());
        }
        cx.notify();
    }

    fn switch_session(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.closing.is_some()
            || self.input.pasting.is_some()
            || index >= self.sessions.len()
        {
            return;
        }
        self.active = index;
        self.notice = None;
        self.reveal_active_tab = true;
        self.input.set_surface(Surface::Terminal);
        if self.sessions[index].search.open {
            self.focus_find();
        }
        self.selecting = false;
        window.focus(&self.focus);
        cx.notify();
    }

    fn workspace_surface(&self) -> Surface {
        if self.sessions.is_empty() {
            Surface::Board
        } else {
            Surface::Terminal
        }
    }

    fn show_surface(&mut self, surface: Surface, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.closing.is_some() || self.input.pasting.is_some() {
            return;
        }
        self.input.set_surface(surface);
        self.notice = None;
        self.selecting = false;
        if surface == Surface::Connection {
            self.input.editing_connection = None;
            self.input.fields = Default::default();
            self.input.field = 1;
            self.form_error.clear();
            self.validate_destination = false;
            self.input.advanced = false;
            self.connection_revision += 1;
        }
        window.focus(&self.focus);
        cx.notify();
    }

    fn edit_connection(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.background_enabled() {
            return;
        }
        let Some(connection) = self.settings.connections.get(index).cloned() else {
            return;
        };
        self.show_surface(Surface::Connection, window, cx);
        self.input.editing_connection = Some(index);
        self.input.advanced = !connection.identity.is_empty() || !connection.jump.is_empty();
        let values = [
            connection.name,
            connection.host,
            connection.user,
            connection
                .port
                .map_or_else(String::new, |port| port.to_string()),
            connection.identity,
            connection.jump,
        ];
        for (editor, value) in self.input.fields.iter_mut().zip(values) {
            if let Err(error) = editor.replace(None, &value) {
                self.form_error = error;
                break;
            }
        }
        cx.notify();
    }

    fn connect_saved(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(connection) = self.settings.connections.get(index).cloned() {
            self.open_ssh(connection, false, cx);
        }
    }

    fn browse_identity(&mut self, cx: &mut Context<Self>) {
        let revision = self.connection_revision;
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("选择 SSH 身份文件", "Select SSH identity file").into()),
        });
        cx.spawn(async move |view, cx| {
            let result = prompt.await;
            let _ = view.update(cx, |this, cx| {
                if this.connection_revision != revision || !this.input.connection_enabled() {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            let field = &mut this.input.fields[4];
                            field.anchor = 0;
                            field.cursor = field.text.len();
                            if let Err(error) = field.replace(None, &path.to_string_lossy()) {
                                this.form_error = error;
                            }
                            this.input.field = 4;
                            this.input.form_button = None;
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => {
                        this.form_error = tr!(
                            format!("选择身份文件失败：{error}"),
                            format!("Select identity file: {error}")
                        )
                    }
                    Err(error) => {
                        this.form_error = tr!(
                            format!("文件选择器未响应：{error}"),
                            format!("File picker did not respond: {error}")
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_close(&mut self, target: CloseTarget, window: &mut Window, cx: &mut Context<Self>) {
        let needs_confirmation = match target {
            CloseTarget::Tab(id) => self
                .sessions
                .iter()
                .any(|s| s.id == id && s.status.is_running()),
            CloseTarget::Window => self.sessions.iter().any(|s| s.status.is_running()),
            CloseTarget::Connection(_) => true,
        };
        if !needs_confirmation {
            self.finish_close(target, window, cx);
            return;
        }
        self.input.begin_close(target);
        self.selecting = false;
        window.focus(&self.focus);
        cx.notify();
    }

    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prompt) = self.input.closing.take() {
            self.finish_close(prompt.target, window, cx);
        }
    }

    fn finish_close(&mut self, target: CloseTarget, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            CloseTarget::Window => {
                self.sessions.clear();
                window.remove_window();
                cx.quit();
            }
            CloseTarget::Tab(id) => {
                if let Some(index) = self.sessions.iter().position(|session| session.id == id) {
                    self.sessions.remove(index);
                    if index < self.active {
                        self.active -= 1;
                    }
                    self.active = self.active.min(self.sessions.len().saturating_sub(1));
                    self.reveal_active_tab = true;
                    if self.sessions.is_empty() {
                        self.input.set_surface(Surface::Board);
                    } else {
                        self.input.set_surface(Surface::Terminal);
                        if self.sessions[self.active].search.open {
                            self.focus_find();
                        }
                    }
                }
                window.focus(&self.focus);
            }
            CloseTarget::Connection(index) => {
                if let Some(connection) = self.settings.connections.get(index) {
                    let name = connection.name.clone();
                    let mut settings = self.settings.clone();
                    settings.connections.remove(index);
                    match self.persist_settings(settings) {
                        Ok(()) => {
                            self.action(Action::ReturnToTerminal, window, cx);
                            self.show_notice(
                                tr!(
                                    format!("已移除「{name}」，现有会话不受影响。"),
                                    format!("Removed {name}. Open sessions were not changed.")
                                ),
                                cx,
                            );
                        }
                        Err(error) => self.report_error(error),
                    }
                }
            }
        }
        cx.notify();
    }

    fn cancel_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.closing = None;
        window.focus(&self.focus);
        cx.notify();
    }

    fn mode(&self) -> TermMode {
        self.sessions
            .get(self.active)
            .map(|s| *s.backend.model().lock().mode())
            .unwrap_or_default()
    }

    fn focus_find(&mut self) {
        self.notice = None;
        let Some(session) = self.sessions.get_mut(self.active) else {
            return;
        };
        session.search.open = true;
        let query = session.search.query.clone();
        self.input.set_surface(Surface::Find);
        self.input.find = Default::default();
        if let Err(error) = self.input.find.replace(None, &query) {
            session.search.error = error;
        }
        self.input.find.anchor = 0;
    }

    fn sync_find(&mut self) {
        if self.input.surface == Surface::Find
            && self.input.find.marked.is_none()
            && let Some(session) = self.sessions.get_mut(self.active)
        {
            session.search.set_query(&self.input.find.text);
        }
    }

    fn review_paste(&mut self, text: String, cx: &mut Context<Self>) {
        if !self.input.terminal_enabled() {
            return;
        }
        let Some(session) = self.sessions.get_mut(self.active) else {
            return;
        };
        if !session.status.is_running() {
            session.error = tr!(
                "会话已结束，未粘贴内容。",
                "This session has ended. Nothing was pasted."
            )
            .into();
            return;
        }
        match PasteReview::new(session.id, text) {
            Err(error) => session.error = error,
            Ok(review) if review.needs_confirmation() => {
                self.input.cancel_composition();
                self.input.pasting = Some(review);
                self.selecting = false;
            }
            Ok(review) => self.send_paste(review, cx),
        }
    }

    fn send_paste(&mut self, review: PasteReview, cx: &mut Context<Self>) {
        if !self.input.terminal_enabled() {
            return;
        }
        let Some(session) = self.sessions.get(self.active) else {
            return;
        };
        if !review.allows_target(session.id, session.status.is_running()) {
            self.show_notice(
                tr!(
                    "目标会话已切换或结束，已取消粘贴，未发送内容。",
                    "Paste cancelled: its target is no longer active and running. Nothing was sent."
                )
                .into(),
                cx,
            );
            return;
        }
        let mode = *session.backend.model().lock().mode();
        if let Some(bytes) = nosh_desktop::terminal::keyboard_input(
            &eframe::egui::Event::Paste(review.text),
            mode,
            eframe::egui::Modifiers::NONE,
        ) {
            self.write(bytes);
        }
    }

    fn report_error(&mut self, error: String) {
        if self.input.surface == Surface::Connection {
            self.form_error = error;
        } else {
            self.error = error;
        }
    }

    fn write(&mut self, bytes: Vec<u8>) {
        // All keyboard, clipboard and native text paths share this final PTY gate.
        if !self.input.terminal_enabled() {
            return;
        }
        self.notice = None;
        if let Some(session) = self.sessions.get_mut(self.active) {
            if !matches!(session.status, ProcessState::Running) {
                session.error = tr!(
                    "会话已结束，请新建会话。",
                    "This session has ended. Open a new session to continue."
                )
                .into();
            } else if let Err(error) = session.backend.write(bytes) {
                session.error = tr!(
                    format!("终端输入失败：{error}"),
                    format!("Terminal input: {error}")
                );
            } else {
                session.error.clear();
                session
                    .backend
                    .model()
                    .lock()
                    .scroll_display(Scroll::Bottom);
            }
        }
    }

    fn action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Action::None => {}
            Action::Write(bytes) => self.write(bytes),
            Action::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            Action::CopyTerminal => {
                if self.input.background_enabled()
                    && let Some(text) = self
                        .sessions
                        .get(self.active)
                        .and_then(|s| s.backend.model().lock().selection_to_string())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            Action::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    match self.input.paste(&text) {
                        Ok(action) => self.action(action, window, cx),
                        Err(error) => self.report_error(error),
                    }
                }
            }
            Action::PasteText(text) => self.review_paste(text, cx),
            Action::ConfirmPaste => {
                if let Some(review) = self.input.pasting.take() {
                    self.send_paste(review, cx);
                    window.focus(&self.focus);
                }
            }
            Action::CancelPaste => {
                self.input.pasting = None;
                window.focus(&self.focus);
            }
            Action::OpenFind => {
                self.focus_find();
                window.focus(&self.focus);
            }
            Action::CloseFind => {
                if let Some(session) = self.sessions.get_mut(self.active) {
                    session.search.open = false;
                }
                self.input.set_surface(Surface::Terminal);
                window.focus(&self.focus);
            }
            Action::MoveFind(reverse) => {
                self.sync_find();
                if let Some(session) = self.sessions.get_mut(self.active) {
                    session.search.navigate(
                        &mut session.backend.model().lock(),
                        session.backend.content_revision(),
                        reverse,
                    );
                }
            }
            Action::ActivateTab(id) => {
                if let Some(index) = self.sessions.iter().position(|s| s.id == id) {
                    self.switch_session(index, window, cx);
                }
            }
            Action::OpenSessionMenu => {
                if self.input.background_enabled() {
                    self.input.cancel_composition();
                    self.input.new_session = Some(SessionChoice::Local);
                    self.selecting = false;
                    window.focus(&self.focus);
                }
            }
            Action::CloseSessionMenu => {
                self.input.new_session = None;
                window.focus(&self.focus);
            }
            Action::NewLocal => {
                self.input.new_session = None;
                self.open_local(cx);
                window.focus(&self.focus);
            }
            Action::NewConnection => self.show_surface(Surface::Connection, window, cx),
            Action::ToggleAdvanced => self.input.advanced = !self.input.advanced,
            Action::BrowseIdentity => self.browse_identity(cx),
            Action::DeleteConnection => {
                if let Some(index) = self.input.editing_connection {
                    self.request_close(CloseTarget::Connection(index), window, cx);
                }
            }
            Action::ToggleConnections => {
                self.connections_visible = Some(!self.connections_visible(window));
                self.reveal_active_tab = true;
                cx.notify();
            }
            Action::SwitchTab(reverse) if !self.sessions.is_empty() => {
                self.switch_session(
                    (self.active + if reverse { self.sessions.len() - 1 } else { 1 })
                        % self.sessions.len(),
                    window,
                    cx,
                );
            }
            Action::SwitchTab(_) => {}
            Action::RequestClose => {
                if let Some(session) = self.sessions.get(self.active) {
                    self.request_close(CloseTarget::Tab(session.id), window, cx);
                }
            }
            Action::ConfirmClose => self.confirm_close(window, cx),
            Action::CancelClose => self.cancel_close(window, cx),
            Action::Connect => self.submit_connection(true, false, cx),
            Action::SaveAndConnect => self.submit_connection(true, true, cx),
            Action::SaveConnection => self.submit_connection(false, true, cx),
            Action::ReturnToTerminal => self.show_surface(self.workspace_surface(), window, cx),
            Action::Zoom(delta) => {
                self.settings.font_size = if delta == 0 {
                    14.
                } else {
                    (self.settings.font_size + f32::from(delta)).clamp(10., 24.)
                };
                if let Some(path) = &self.settings_path
                    && let Err(error) = self.settings.save(path)
                {
                    self.report_error(error);
                }
            }
        }
        self.sync_find();
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let action = self.input.key(event, self.mode());
        let handled = self.input.closing.is_some()
            || self.input.pasting.is_some()
            || self.input.new_session.is_some()
            || self.input.surface != Surface::Terminal
            || action != Action::None;
        self.action(action, window, cx);
        if handled {
            cx.stop_propagation();
        }
    }

    fn commit(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.input.commit(range, text) {
            Ok(action) => self.action(action, window, cx),
            Err(error) => {
                self.report_error(error);
                cx.notify();
            }
        }
    }

    fn mouse(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.surface == Surface::Find && self.input.background_enabled() {
            self.input.set_surface(Surface::Terminal);
        }
        if !self.input.terminal_enabled() {
            return;
        }
        window.focus(&self.focus);
        self.selecting = true;
        self.select(event.position, true);
        cx.notify();
    }

    fn select(&mut self, pos: Point<Pixels>, start: bool) {
        if !self.input.terminal_enabled() {
            return;
        }
        if let Some(session) = self.sessions.get(self.active) {
            let col = ((pos.x - self.bounds.left()) / self.cell.width).max(0.) as usize;
            let row = ((pos.y - self.bounds.top()) / self.cell.height).max(0.) as usize;
            session.backend.select(col, row, start);
        }
    }

    fn prepare_terminal(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bounds = bounds;
        self.cell = gpui_terminal::cell_size(self.settings.font_size, window);
        if let Some(session) = self.sessions.get_mut(self.active)
            && let Err(error) = session.backend.resize(
                (bounds.size.width / self.cell.width) as u16,
                (bounds.size.height / self.cell.height) as u16,
                f32::from(self.cell.width) as u16,
                f32::from(self.cell.height) as u16,
            )
        {
            session.error = tr!(
                format!("调整终端大小失败：{error}"),
                format!("Resize terminal: {error}")
            );
            cx.notify();
        }
    }

    fn button(
        label: impl Into<SharedString>,
        id: impl Into<gpui::ElementId>,
        primary: bool,
    ) -> gpui::Stateful<gpui::Div> {
        Self::styled_button(
            label,
            id,
            if primary {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Standard
            },
        )
    }
    fn styled_button(
        label: impl Into<SharedString>,
        id: impl Into<gpui::ElementId>,
        style: ButtonStyle,
    ) -> gpui::Stateful<gpui::Div> {
        let (background, border, foreground, hover, active) = match style {
            ButtonStyle::Standard => (RAISED, BORDER, INK, HOVER, 0x394655),
            ButtonStyle::Primary => (GREEN, GREEN, CHROME, 0x9be4ce, 0x6cc5a9),
            ButtonStyle::Danger => (0xb94858, 0xb94858, 0xffffff, 0xce5b6b, 0xa63a49),
        };
        div()
            .id(id)
            .px_3()
            .h(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(background))
            .text_color(rgb(foreground))
            .hover(move |style| style.bg(rgb(hover)))
            .active(move |style| style.bg(rgb(active)))
            .cursor_pointer()
            .child(label.into())
    }

    fn tag(label: impl Into<SharedString>, color: u32) -> gpui::Div {
        div()
            .px_1()
            .h(px(18.))
            .flex()
            .items_center()
            .rounded(px(4.))
            .bg(rgba((color << 8) | 0x18))
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(color))
            .child(label.into())
    }

    fn modal_overlay() -> gpui::Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x0b0f18bb))
            .occlude()
    }

    fn dialog_panel() -> gpui::Div {
        div()
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(SURFACE))
            .shadow_lg()
            .flex()
            .flex_col()
    }

    fn toolbar_button(
        label: impl Into<SharedString>,
        id: impl Into<gpui::ElementId>,
    ) -> gpui::Stateful<gpui::Div> {
        Self::button(label, id, false)
            .h(px(28.))
            .px_2()
            .text_size(px(12.))
            .text_color(rgb(MUTED))
            .border_color(rgba(0))
            .bg(rgba(0))
    }

    fn connections_visible(&self, window: &Window) -> bool {
        self.connections_visible.unwrap_or(
            window.viewport_size().width >= px(1000.) && !self.settings.connections.is_empty(),
        )
    }

    #[cfg(target_os = "windows")]
    fn caption_buttons(&self, window: &Window) -> gpui::Div {
        let enabled = self.input.background_enabled();
        let mut buttons = div().flex().h_full().flex_shrink_0();
        for (area, glyph) in [
            (gpui::WindowControlArea::Min, "\u{e921}"),
            (
                gpui::WindowControlArea::Max,
                if window.is_maximized() {
                    "\u{e923}"
                } else {
                    "\u{e922}"
                },
            ),
            (gpui::WindowControlArea::Close, "\u{e8bb}"),
        ] {
            let close = area == gpui::WindowControlArea::Close;
            buttons = buttons.child(
                div()
                    .w(px(46.))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_family("Segoe MDL2 Assets")
                    .text_size(px(10.))
                    .when(enabled, |button| {
                        button.window_control_area(area).hover(move |style| {
                            style
                                .bg(rgb(if close { 0xc42b1c } else { HOVER }))
                                .text_color(rgb(if close { 0xffffff } else { INK }))
                        })
                    })
                    .child(glyph),
            );
        }
        buttons
    }

    fn header(&self, _window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let view = cx.entity();
        div()
            .h(px(40.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .pl_2()
            .border_b_1()
            .border_color(rgb(BORDER))
            .bg(rgb(CHROME))
            .when(cfg!(target_os = "windows"), |header| {
                header.child(
                    div()
                        .w(px(32.))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(self.input.background_enabled(), |logo| {
                            logo.window_control_area(gpui::WindowControlArea::Drag)
                        })
                        .child(
                            div()
                                .size(px(26.))
                                .rounded(px(6.))
                                .bg(rgb(GREEN))
                                .text_color(rgb(CHROME))
                                .font_family("Consolas")
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_size(px(14.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child("n_"),
                        ),
                )
            })
            .child(
                Self::toolbar_button("\u{2630}", "connections-toggle")
                    .w(px(32.))
                    .px_0()
                    .text_size(px(16.))
                    .when(self.connections_visible(_window), |button| {
                        button.text_color(rgb(GREEN)).bg(rgba((GREEN << 8) | 0x18))
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.action(Action::ToggleConnections, window, cx)
                    })),
            )
            .child(self.session_tabs(cx))
            .when(self.tabs_scroll.max_offset().width > px(0.), |header| {
                header.children([("<", "previous-tab", true), (">", "next-tab", false)].map(
                    |(label, id, reverse)| {
                        Self::toolbar_button(label, id)
                            .w(px(24.))
                            .px_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.action(Action::SwitchTab(reverse), window, cx)
                            }))
                    },
                ))
            })
            .child(
                Self::toolbar_button("+", "new-session")
                    .relative()
                    .w(px(32.))
                    .px_0()
                    .text_size(px(20.))
                    .text_color(rgb(GREEN))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.action(Action::OpenSessionMenu, window, cx);
                    }))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), _, cx| {
                                view.update(cx, |this, _| this.new_session_bounds = bounds);
                            },
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
            .child(div().flex_1().min_w(px(32.)).h_full().when(
                cfg!(target_os = "windows") && self.input.background_enabled(),
                |space| space.window_control_area(gpui::WindowControlArea::Drag),
            ))
            .map(|header| {
                #[cfg(target_os = "windows")]
                {
                    header.child(self.caption_buttons(_window))
                }
                #[cfg(not(target_os = "windows"))]
                {
                    header.pr_2()
                }
            })
    }

    fn new_session_menu(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let left = self
            .new_session_bounds
            .left()
            .min(window.viewport_size().width - px(288.))
            .max(px(8.));
        div()
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.action(Action::CloseSessionMenu, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    this.action(Action::CloseSessionMenu, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                Self::dialog_panel()
                    .absolute()
                    .left(left)
                    .top(self.new_session_bounds.bottom() + px(6.))
                    .w(px(280.))
                    .p_1()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(
                        [
                            (
                                SessionChoice::Local,
                                tr!("本地终端", "Local terminal"),
                                "Ctrl+Shift+T",
                            ),
                            (
                                SessionChoice::Ssh,
                                tr!("SSH 连接…", "SSH connection..."),
                                "Ctrl+Shift+N",
                            ),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(index, (choice, label, shortcut))| {
                            div()
                                .id(("new-session-choice", index))
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .h(px(36.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .when(self.input.new_session == Some(choice), |item| {
                                    item.bg(rgb(HOVER))
                                })
                                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                    if this.input.new_session.is_some()
                                        && this.input.new_session != Some(choice)
                                    {
                                        this.input.new_session = Some(choice);
                                        cx.notify();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.action(choice.action(), window, cx);
                                }))
                                .child(label)
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgb(MUTED))
                                        .child(shortcut),
                                )
                        }),
                    ),
            )
    }

    fn connection_list(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut saved = div()
            .id("saved-targets")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        if self.settings.connections.is_empty() {
            saved = saved.child(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(tr!("保存 SSH 连接后，点击名称即可连接，点击「编辑」可修改设置。", "Save an SSH target to reconnect here in one click. Use Edit to change its settings.")),
            );
        }
        for (index, connection) in self.settings.connections.iter().enumerate() {
            saved = saved.child(
                div()
                    .id(("saved", index))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .mx_2()
                    .px_2()
                    .py_2()
                    .rounded(px(6.))
                    .hover(|style| style.bg(rgb(HOVER)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.connect_saved(index, cx);
                        window.focus(&this.focus);
                    }))
                    .child(Self::tag("SSH", BLUE))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(connection.name.clone()))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(MUTED))
                                    .truncate()
                                    .child(connection.target()),
                            ),
                    )
                    .child(
                        Self::toolbar_button(tr!("编辑", "Edit"), ("edit-saved", index))
                            .px_1()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.edit_connection(index, window, cx);
                            })),
                    ),
            );
        }
        div()
            .id("connection-list")
            .w(px(232.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(rgb(BORDER))
            .bg(rgb(SURFACE))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(48.))
                    .flex_shrink_0()
                    .px_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(tr!("连接", "Connections"))
                    .child(Self::tag(
                        format!("{}", self.settings.connections.len()),
                        MUTED,
                    )),
            )
            .child(
                div().px_3().py_2().child(
                    Self::button(
                        tr!("+ 添加 SSH 连接", "+ Add SSH target"),
                        "add-saved",
                        false,
                    )
                    .w_full()
                    .text_color(rgb(BLUE))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_surface(Surface::Connection, window, cx);
                    })),
                ),
            )
            .child(saved)
    }

    fn notice_bar(&self, message: &str, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .text_color(rgb(INK))
            .child(div().min_w_0().truncate().child(message.to_owned()))
            .child(
                Self::toolbar_button(tr!("关闭", "Dismiss"), "dismiss-notice")
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    })),
            )
    }

    fn stage(&self, cx: &mut Context<Self>) -> gpui::Div {
        let view = cx.entity();
        let paint_view = view.clone();
        let input_view = view.clone();
        let Some(session) = self.sessions.get(self.active) else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(rgb(0x1c1e26))
                .text_color(rgb(0xc9ccd4))
                .child(
                    div()
                        .text_size(px(18.))
                        .child(tr!("暂无会话", "No open sessions")),
                )
                .when_some(self.notice.as_ref(), |board, (message, _)| {
                    board.child(self.notice_bar(message, cx))
                })
                .child(div().text_color(rgb(MUTED)).child(tr!(
                    "Ctrl+Shift+T  新建本地终端    /    Ctrl+Shift+N  SSH 连接",
                    "Ctrl+Shift+T  New local terminal    /    Ctrl+Shift+N  Connect via SSH"
                )))
                .child(
                    Self::button(
                        tr!("新建本地终端", "New local terminal"),
                        "empty-local",
                        true,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.action(Action::NewLocal, window, cx);
                    })),
                );
        };
        let identity = session.identity();
        let status = session.status_label();
        let status_color = session.status_color();
        let is_exited = !matches!(session.status, ProcessState::Running);
        let terminal = div()
            .id("terminal")
            .relative()
            .flex_1()
            .min_h_0()
            .p_2()
            .overflow_hidden()
            .bg(rgb(0x1c1e26))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.selecting {
                    this.select(event.position, false);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                if this.input.terminal_enabled()
                    && let Some(session) = this.sessions.get(this.active)
                {
                    let lines = event.delta.pixel_delta(this.cell.height).y / this.cell.height;
                    session
                        .backend
                        .model()
                        .lock()
                        .scroll_display(Scroll::Delta(lines.round() as i32));
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        view.update(cx, |this, cx| this.prepare_terminal(bounds, window, cx))
                    },
                    move |bounds, (), window, cx| {
                        let focus = paint_view.read(cx).focus.clone();
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, input_view),
                            cx,
                        );
                        paint_view.update(cx, |this, cx| {
                            if let Some(session) = this.sessions.get_mut(this.active) {
                                session.search.editing = this.input.surface == Surface::Find
                                    && this.input.find_focus == 0;
                                match gpui_terminal::paint(
                                    &session.backend,
                                    bounds,
                                    this.cell,
                                    this.settings.font_size,
                                    &mut session.search,
                                    window,
                                    cx,
                                ) {
                                    Ok(true) => window.request_animation_frame(),
                                    Ok(false) => {}
                                    Err(error) => {
                                        session.error = tr!(
                                            format!("绘制终端失败：{error:#}"),
                                            format!("Draw terminal: {error:#}")
                                        );
                                        cx.notify();
                                    }
                                }
                            }
                        });
                    },
                )
                .size_full(),
            )
            .when(session.search.open, |terminal| {
                terminal.child(self.find_bar(cx))
            });
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(rgb(SURFACE))
            .overflow_hidden()
            .child(
                div()
                    .h(px(34.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(Self::tag(session.kind_label(), session.accent()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(identity),
                            ),
                    )
                    .child(
                        Self::toolbar_button(tr!("查找输出", "Find output"), "terminal-find")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.action(Action::OpenFind, window, cx)
                            })),
                    )
                    .child(
                        Self::toolbar_button(tr!("复制", "Copy"), "terminal-copy").when(
                            self.input.background_enabled(),
                            |button| {
                                button.on_click(cx.listener(|this, _, window, cx| {
                                    this.action(Action::CopyTerminal, window, cx);
                                }))
                            },
                        ),
                    )
                    .child(
                        Self::toolbar_button(tr!("粘贴", "Paste"), "terminal-paste")
                            .when(session.status.is_running(), |button| {
                                button.on_click(cx.listener(|this, _, window, cx| {
                                    this.show_surface(Surface::Terminal, window, cx);
                                    this.action(Action::Paste, window, cx);
                                }))
                            })
                            .when(!session.status.is_running(), |button| button.opacity(0.5)),
                    ),
            )
            .when(is_exited, |stage| {
                stage.child(
                    div()
                        .px_3()
                        .py_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .bg(rgb(if session.status.is_failure() {
                            ERROR_SURFACE
                        } else {
                            RAISED
                        }))
                        .text_color(rgb(if session.status.is_failure() {
                            RED
                        } else {
                            MUTED
                        }))
                        .text_size(px(12.))
                        .child(tr!(
                            format!("{status}。已保留输出。"),
                            format!("{status}. Output preserved.")
                        ))
                        .child(
                            Self::toolbar_button(tr!("新建本地终端", "New local"), "exited-new")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.action(Action::NewLocal, window, cx);
                                })),
                        ),
                )
            })
            .when(!session.error.is_empty(), |stage| {
                stage.child(
                    div()
                        .px_3()
                        .py_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .bg(rgb(ERROR_SURFACE))
                        .text_color(rgb(RED))
                        .child(
                            div()
                                .flex_1()
                                .child(format!("{}: {}", session.title, session.error)),
                        )
                        .child(
                            Self::toolbar_button(tr!("关闭", "Dismiss"), "dismiss-session-error")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(session) = this.sessions.get_mut(this.active) {
                                        session.error.clear();
                                    }
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(terminal)
            .child(
                div()
                    .h(px(30.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .px_3()
                    .gap_2()
                    .bg(rgb(CHROME))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(11.))
                    .text_color(rgb(MUTED))
                    .child(div().size(px(6.)).rounded_full().bg(rgb(status_color)))
                    .when(self.notice.is_none(), |bar| bar.child(status))
                    .when_some(self.notice.as_ref(), |bar, (message, _)| {
                        bar.child(self.notice_bar(message, cx))
                    })
                    .child(div().flex_1().min_w_0())
                    .when(!self.input.terminal_enabled(), |bar| {
                        bar.child(tr!("已暂停输入", "Input paused"))
                    })
                    .child(
                        Self::toolbar_button("-", "zoom-out")
                            .px_1()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.action(Action::Zoom(-1), window, cx);
                            })),
                    )
                    .child(format!("{} px", self.settings.font_size))
                    .child(
                        Self::toolbar_button("+", "zoom-in")
                            .px_1()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.action(Action::Zoom(1), window, cx);
                            })),
                    ),
            )
    }

    fn session_tabs(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut cards = div()
            .id("session-tabs")
            .flex()
            .w(px(self.sessions.len() as f32 * 180.))
            .min_w_0()
            .overflow_x_scroll()
            .track_scroll(&self.tabs_scroll)
            .h_full();
        for (index, session) in self.sessions.iter().enumerate() {
            let id = session.id;
            let selected = self.active == index;
            cards = cards.child(
                div()
                    .id(("session", id))
                    .w(px(180.))
                    .flex_shrink_0()
                    .px_2()
                    .mt(px(4.))
                    .rounded_t(px(6.))
                    .flex()
                    .items_center()
                    .border_b_2()
                    .border_color(if selected { rgb(GREEN) } else { rgba(0) })
                    .bg(rgb(if selected { 0x2b343e } else { CHROME }))
                    .text_color(rgb(if selected { INK } else { MUTED }))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(if selected { 0x2b343e } else { HOVER })))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.action(Action::ActivateTab(id), window, cx)
                    }))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .items_center()
                            .w_full()
                            .child(
                                div()
                                    .size(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(rgb(session.status_color())),
                            )
                            .child(Self::tag(
                                match session.kind {
                                    SessionKind::Local => ">_",
                                    SessionKind::Ssh(_) => "SSH",
                                },
                                session.accent(),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .truncate()
                                    .child(session.title.clone()),
                            )
                            .child(
                                div()
                                    .id(("close-session", id))
                                    .text_color(rgb(MUTED))
                                    .size(px(28.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(HOVER)).text_color(rgb(INK)))
                                    .child("\u{00d7}")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.request_close(CloseTarget::Tab(id), window, cx);
                                    })),
                            ),
                    ),
            );
        }
        cards
    }

    fn field(
        &self,
        index: usize,
        label: &'static str,
        placeholder: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        self.text_field(EditorTarget::Connection(index), label, placeholder, cx)
    }

    fn text_field(
        &self,
        target: EditorTarget,
        label: &'static str,
        placeholder: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let index = target.slot();
        let view = cx.entity();
        let paint_view = view.clone();
        let input_view = view.clone();
        let focused = self.input.active_editor() == Some(target);
        let error = if self.validate_destination && target != EditorTarget::Find {
            self.input
                .destination()
                .err()
                .filter(|(field, _)| *field == index)
        } else {
            None
        };
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .when(target != EditorTarget::Find, |field| {
                field.child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(MUTED))
                        .child(label),
                )
            })
            .child(
                div()
                    .id(("connection-field", index))
                    .h(px(32.))
                    .px_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(rgb(if error.is_some() {
                        RED
                    } else if focused {
                        GREEN
                    } else {
                        BORDER
                    }))
                    .bg(rgb(INPUT))
                    .overflow_hidden()
                    .cursor(gpui::CursorStyle::IBeam)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            match target {
                                EditorTarget::Connection(index)
                                    if this.input.connection_enabled() =>
                                {
                                    this.input.field = index;
                                    this.input.form_button = None;
                                }
                                EditorTarget::Find
                                    if this
                                        .sessions
                                        .get(this.active)
                                        .is_some_and(|s| s.search.open)
                                        && this.input.closing.is_none()
                                        && this.input.pasting.is_none() =>
                                {
                                    this.input.set_surface(Surface::Find);
                                    this.input.find_focus = 0;
                                }
                                _ => return,
                            }
                            let offset = this.field_layouts[index]
                                .as_ref()
                                .map(|line| {
                                    line.closest_index_for_x(
                                        event.position.x - this.field_bounds[index].left()
                                            + this.field_offsets[index],
                                    )
                                })
                                .unwrap_or(0);
                            this.input
                                .editor_mut(target)
                                .move_cursor(offset, event.modifiers.shift);
                            window.focus(&this.focus);
                            cx.notify();
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                view.update(cx, |this, _| {
                                    this.field_bounds[index] = bounds;
                                    let editor = this.input.editor(target);
                                    let text: SharedString = if editor.text.is_empty() {
                                        placeholder.into()
                                    } else {
                                        editor.text.clone().into()
                                    };
                                    let line = window.text_system().shape_line(
                                        text.clone(),
                                        px(14.),
                                        &[TextRun {
                                            len: text.len(),
                                            font: font("Segoe UI"),
                                            color: rgb(if editor.text.is_empty() {
                                                MUTED
                                            } else {
                                                INK
                                            })
                                            .into(),
                                            background_color: None,
                                            underline: None,
                                            strikethrough: None,
                                        }],
                                        None,
                                    );
                                    this.field_offsets[index] = (line.x_for_index(editor.cursor)
                                        - bounds.size.width
                                        + px(4.))
                                    .max(px(0.));
                                    this.field_layouts[index] = Some(line.clone());
                                    line
                                })
                            },
                            move |bounds, line, window, cx| {
                                let focus = paint_view.read(cx).focus.clone();
                                if focused {
                                    window.handle_input(
                                        &focus,
                                        ElementInputHandler::new(bounds, input_view),
                                        cx,
                                    );
                                }
                                paint_view.update(cx, |this, cx| {
                                    let editor = this.input.editor(target);
                                    let origin = bounds.origin
                                        + point(
                                            -this.field_offsets[index],
                                            (bounds.size.height - px(22.)) / 2.,
                                        );
                                    let selection = editor.selection();
                                    if focused && !selection.is_empty() {
                                        let start = line.x_for_index(selection.start);
                                        let end = line.x_for_index(selection.end);
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                origin + point(start, px(0.)),
                                                size(end - start, px(22.)),
                                            ),
                                            rgb(0x35564f),
                                        ));
                                    }
                                    if let Err(error) = line.paint(origin, px(22.), window, cx) {
                                        eprintln!("nosh-gpui: draw text field: {error:#}");
                                    }
                                    if focused {
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                origin
                                                    + point(
                                                        line.x_for_index(editor.cursor),
                                                        px(0.),
                                                    ),
                                                size(px(1.5), px(22.)),
                                            ),
                                            rgb(GREEN),
                                        ));
                                        if let Some(marked) = &editor.marked {
                                            window.paint_quad(fill(
                                                Bounds::new(
                                                    origin
                                                        + point(
                                                            line.x_for_index(marked.start),
                                                            px(21.),
                                                        ),
                                                    size(
                                                        line.x_for_index(marked.end)
                                                            - line.x_for_index(marked.start),
                                                        px(1.),
                                                    ),
                                                ),
                                                rgb(GREEN),
                                            ));
                                        }
                                    }
                                });
                            },
                        )
                        .size_full(),
                    ),
            )
            .when_some(error, |field, (_, message)| {
                field.child(div().text_size(px(12.)).text_color(rgb(RED)).child(message))
            })
    }

    fn connection_button(
        &self,
        label: &'static str,
        id: &'static str,
        button: ConnectionButton,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        Self::button(label, id, button == ConnectionButton::Connect)
            .when(self.input.form_button == Some(button), |control| {
                control.border_2().border_color(rgb(INK))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.input.cancel_composition();
                    this.input.form_button = Some(button);
                    window.focus(&this.focus);
                    cx.notify();
                }),
            )
            .on_click(
                cx.listener(move |this, _, window, cx| this.action(button.action(), window, cx)),
            )
    }

    fn find_bar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let search = &self.sessions[self.active].search;
        div()
            .absolute()
            .when(search.bar_at_bottom, |bar| bar.bottom_0())
            .when(!search.bar_at_bottom, |bar| bar.top_0())
            .right_0()
            .w_full()
            .max_w(px(520.))
            .p_2()
            .rounded_bl(px(6.))
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(SURFACE))
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .gap_1()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(self.text_field(
                        EditorTarget::Find,
                        "",
                        tr!("查找屏幕和历史输出", "Find output / screen + history"),
                        cx,
                    )))
                    .children(
                        [
                            (
                                tr!("上一项", "Prev"),
                                "find-prev",
                                Action::MoveFind(true),
                                1,
                            ),
                            (
                                tr!("下一项", "Next"),
                                "find-next",
                                Action::MoveFind(false),
                                2,
                            ),
                            ("Esc", "find-close", Action::CloseFind, 3),
                        ]
                        .into_iter()
                        .map(|(label, id, action, focus)| {
                            Self::toolbar_button(label, id)
                                .border_color(rgb(
                                    if self.input.surface == Surface::Find
                                        && self.input.find_focus == focus
                                    {
                                        GREEN
                                    } else {
                                        BORDER
                                    },
                                ))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.action(action.clone(), window, cx);
                                }))
                        }),
                    ),
            )
            .child(
                div()
                    .mt_1()
                    .flex()
                    .gap_2()
                    .text_size(px(11.))
                    .text_color(rgb(MUTED))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(if search.error.is_empty() { MUTED } else { RED }))
                            .child(search.label()),
                    )
                    .child(if search.limited {
                        tr!(
                            format!("仅最近 {} 行", search.rows),
                            format!("Recent {} rows / bounded", search.rows)
                        )
                    } else {
                        tr!("屏幕和历史输出 / 纯文本", "Screen + history / literal").into()
                    }),
            )
    }

    fn paste_dialog(&self, cx: &mut Context<Self>) -> gpui::Div {
        let review = self
            .input
            .pasting
            .as_ref()
            .expect("paste dialog requires a pending paste");
        let target = self.sessions.iter().find(|s| s.id == review.target);
        let identity = target.map_or_else(
            || tr!("会话已不可用", "Session no longer available").into(),
            |s| format!("{} / {} / {}", s.title, s.kind_label(), s.identity()),
        );
        Self::modal_overlay().p_4()
            .child(Self::dialog_panel().w_full().max_w(px(640.)).p_4().gap_3()
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(tr!("确认粘贴到终端", "Review terminal paste")))
                .child(div().h(px(22.)).flex_shrink_0().text_color(rgb(BLUE)).truncate().child(identity))
                .child(div().flex_shrink_0().text_size(px(12.)).text_color(rgb(MUTED))
                    .child(tr!(
                        format!("{} 行 / {} 个 UTF-8 字节 / 仅在本机处理预览", review.lines, review.text.len()),
                        format!("{} lines / {} UTF-8 bytes / processed only on this computer", review.lines, review.text.len())
                    )))
                .child(div().id("paste-preview").h(px(140.)).flex_shrink_0().overflow_y_scroll()
                    .p_3().rounded(px(4.)).bg(rgb(INPUT)).font_family("Consolas")
                    .text_size(px(12.)).child(review.preview()))
                .child(div().flex_shrink_0().text_size(px(12.)).text_color(rgb(MUTED))
                    .child(tr!("即使启用了括号粘贴，换行也可能让目标程序执行命令。不会额外发送回车。", "Newlines may execute commands in the receiving program, even with bracketed paste. No extra Enter is added.")))
                .child(div().flex_shrink_0().text_size(px(12.)).text_color(rgb(MUTED))
                    .child(tr!("Enter 执行所选操作 / Esc 取消", "Enter: selected button / Escape: cancel")))
                .child(div().flex_shrink_0().flex().justify_end().gap_2()
                    .child(Self::button(tr!("取消", "Cancel"), "paste-cancel", false)
                        .border_color(rgb(if !review.confirm_selected { GREEN } else { BORDER }))
                        .on_click(cx.listener(|this, _, window, cx| this.action(Action::CancelPaste, window, cx))))
                    .child(Self::styled_button(tr!("粘贴到此会话", "Paste to this session"), "paste-confirm",
                        if review.confirm_selected { ButtonStyle::Danger } else { ButtonStyle::Standard })
                        .on_click(cx.listener(|this, _, window, cx| this.action(Action::ConfirmPaste, window, cx))))))
    }

    fn connection_drawer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let ssh_config = tr!("使用 SSH 配置", "SSH config");
        Self::modal_overlay()
            .p_4()
            .child(
                Self::dialog_panel()
                    .w(px(680.))
                    .h_full()
                    .max_h(px(if self.input.advanced { 530. } else { 410. }))
                    .child(
                        div()
                            .h(px(46.))
                            .flex_shrink_0()
                            .px_4()
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(16.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(if self.input.editing_connection.is_some() {
                                        tr!("编辑 SSH 连接", "Edit SSH target")
                                    } else {
                                        tr!("新建 SSH 连接", "New SSH connection")
                                    }),
                            )
                            .child(Self::tag("OpenSSH", BLUE)),
                    )
                    .child(
                        div()
                            .id("connection-fields")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_4()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .gap_5()
                                    .child(
                                        div().flex_1().min_w_0().flex().flex_col().gap_3()
                                            .child(div().font_weight(gpui::FontWeight::SEMIBOLD)
                                                .child(tr!("连接目标", "Destination")))
                                            .child(self.field(1, tr!("主机或 SSH 别名", "Host or SSH alias"), tr!("必填", "Required"), cx))
                                            .child(div().flex().gap_3()
                                                .child(self.field(2, tr!("用户", "User"), ssh_config, cx))
                                                .child(self.field(3, tr!("端口", "Port"), ssh_config, cx))),
                                    )
                                    .child(
                                        div().flex_1().min_w_0().flex().flex_col().gap_3()
                                            .child(div().font_weight(gpui::FontWeight::SEMIBOLD)
                                                .child(tr!("连接库", "Library")))
                                            .child(self.field(0, tr!("显示名称", "Display name"), tr!("默认使用主机名", "Defaults to host"), cx))
                                            .child(self.connection_button(
                                                if self.input.advanced { tr!("收起高级选项", "Hide advanced access") } else { tr!("高级选项…", "Advanced access...") },
                                                "advanced-access", ConnectionButton::Advanced, cx,
                                            ))
                                            .when(!self.input.advanced && (!self.input.fields[4].text.is_empty() || !self.input.fields[5].text.is_empty()), |column| {
                                                let identity = if self.input.fields[4].text.is_empty() { ssh_config } else { &self.input.fields[4].text };
                                                let jump = if self.input.fields[5].text.is_empty() { ssh_config } else { &self.input.fields[5].text };
                                                column.child(div().text_size(px(12.)).text_color(rgb(BLUE))
                                                    .child(tr!(format!("身份文件：{identity} / 跳板机：{jump}"), format!("Identity: {identity} / Jump: {jump}"))))
                                            }),
                                    ),
                            )
                            .when(self.input.advanced, |fields| {
                                fields.child(
                                    div().pt_3().border_t_1().border_color(rgb(BORDER)).flex().flex_col().gap_3()
                                        .child(div().flex().items_end().gap_2()
                                            .child(self.field(4, tr!("身份文件", "Identity file"), tr!("私钥路径（可选）", "Optional private key path"), cx))
                                            .child(self.connection_button(tr!("浏览…", "Browse..."), "browse-identity", ConnectionButton::Browse, cx).flex_shrink_0()))
                                        .child(self.field(5, tr!("跳板机", "Jump host"), tr!("user@jump:port（可选）", "Optional user@jump:port"), cx)),
                                )
                            })
                            .child(div().text_size(px(12.)).text_color(rgb(MUTED)).child(
                                tr!("连接时会打开独立终端，请在那里验证主机并输入密码。", "Opens a separate SSH terminal. Host verification stays on; passwords are entered there."),
                            ))
                            .when(!self.error.is_empty(), |drawer| {
                                drawer.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(rgb(RED))
                                        .child(self.error.clone()),
                                )
                            })
                            .when(!self.form_error.is_empty(), |dialog| {
                                dialog.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(rgb(RED))
                                        .child(self.form_error.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .p_3()
                            .border_t_1()
                            .border_color(rgb(BORDER))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(self.input.editing_connection.is_some(), |buttons| {
                                        buttons.child(self.connection_button(
                                            tr!("移除…", "Remove..."), "delete-connection", ConnectionButton::Delete, cx,
                                        ).text_color(rgb(RED)))
                                    })
                                    .child(div().flex_1())
                                    .child(self.connection_button(
                                        tr!("取消", "Cancel"),
                                        "cancel-connection",
                                        ConnectionButton::Cancel,
                                        cx,
                                    ))
                                    .child(self.connection_button(
                                        tr!("保存", "Save"),
                                        "save-connection",
                                        ConnectionButton::Save,
                                        cx,
                                    ))
                                    .child(self.connection_button(
                                        tr!("连接", "Connect"),
                                        "connect",
                                        ConnectionButton::Connect,
                                        cx,
                                    )),
                            )
                            .child(
                                div().text_size(px(12.)).text_color(rgb(MUTED)).child(
                                    if self.input.form_button.is_some() {
                                        tr!("Enter / 空格 执行所选操作   Ctrl+Enter 保存并连接   Esc 取消", "Enter / Space: selected button   Ctrl+Enter: save & connect   Esc: cancel")
                                    } else {
                                        tr!("Enter 连接   Ctrl+Enter 保存并连接   Esc 取消", "Enter: connect   Ctrl+Enter: save & connect   Esc: cancel")
                                    },
                                ),
                            ),
                    ),
            )
    }

    fn close_dialog(&self, cx: &mut Context<Self>) -> gpui::Div {
        let prompt = self
            .input
            .closing
            .as_ref()
            .expect("dialog requires close state");
        let (title, description, confirm) = match prompt.target {
            CloseTarget::Window => (
                tr!("关闭所有会话？", "Close the workbench?"),
                tr!("这会停止所有本地终端进程。未保存的内容可能丢失，远程程序可能继续运行。", "Closing the workbench stops every local PTY process. Unsaved terminal work may be lost; remote programs may keep running.").to_owned(),
                tr!("全部关闭", "Close all"),
            ),
            CloseTarget::Tab(id) => {
                let name = self.sessions.iter().find(|session| session.id == id)
                    .map(|s| s.title.as_str()).unwrap_or(tr!("此会话", "this session"));
                (
                    tr!("关闭此会话？", "Close this session?"),
                    tr!(format!("关闭「{name}」会停止其本地终端进程。未保存的内容可能丢失，远程程序可能继续运行。"),
                        format!("Closing {name} stops its local PTY process. Unsaved terminal work may be lost; remote programs may keep running.")),
                    tr!("关闭会话", "Close session"),
                )
            }
            CloseTarget::Connection(index) => {
                let name = self.settings.connections.get(index).map(|c| c.name.as_str()).unwrap_or(tr!("此连接", "this target"));
                (
                    tr!("移除已保存的连接？", "Remove saved target?"),
                    tr!(format!("从连接库移除「{name}」？现有会话和远程程序不受影响。"),
                        format!("Remove {name} from the connection library? Open sessions and remote programs are not affected.")),
                    tr!("移除连接", "Remove target"),
                )
            }
        };
        Self::modal_overlay().child(
            Self::dialog_panel()
                .w(px(440.))
                .p_5()
                .gap_3()
                .child(
                    div()
                        .text_size(px(17.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(description)
                .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child(tr!(
                    "Enter 执行所选操作，Esc 取消，Tab 或方向键切换。",
                    "Enter: selected button. Esc: cancel. Tab / arrows: select."
                )))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Self::button(
                                if matches!(prompt.target, CloseTarget::Connection(_)) {
                                    tr!("保留连接", "Keep target")
                                } else {
                                    tr!("保留会话", "Keep session")
                                },
                                "keep-session",
                                !prompt.confirm_selected,
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.cancel_close(window, cx)),
                            ),
                        )
                        .child(
                            Self::styled_button(
                                confirm,
                                "confirm-close",
                                if prompt.confirm_selected {
                                    ButtonStyle::Danger
                                } else {
                                    ButtonStyle::Standard
                                },
                            )
                            .text_color(rgb(if prompt.confirm_selected {
                                0xffffff
                            } else {
                                RED
                            }))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm_close(window, cx)),
                            ),
                        ),
                ),
        )
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width;
        let overflow = self.tabs_scroll.max_offset().width > px(0.);
        if self.viewport_width != width || self.tabs_overflow != overflow {
            self.viewport_width = width;
            self.tabs_overflow = overflow;
            self.reveal_active_tab = true;
        }
        if std::mem::take(&mut self.reveal_active_tab) {
            let view = cx.entity();
            // Scroll after layout, when new or resized tab bounds are available.
            window.on_next_frame(move |_, cx| {
                view.update(cx, |this, cx| {
                    this.tabs_scroll.scroll_to_item(this.active);
                    cx.notify();
                });
            });
        }
        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(SURFACE))
            .text_color(rgb(INK))
            .font_family("Segoe UI")
            .text_size(px(13.))
            .on_key_down(cx.listener(Self::key))
            .child(self.header(window, cx));
        if !self.error.is_empty() && self.input.surface != Surface::Connection {
            root = root.child(
                div()
                    .px_3()
                    .py_1()
                    .flex()
                    .gap_3()
                    .items_center()
                    .bg(rgb(ERROR_SURFACE))
                    .text_color(rgb(RED))
                    .child(div().flex_1().child(self.error.clone()))
                    .child(
                        Self::button(tr!("关闭", "Dismiss"), "dismiss-error", false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.error.clear();
                                cx.notify();
                            }),
                        ),
                    ),
            );
        }
        root = root.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                // Root focus handling would prevent Windows' default caption actions.
                .track_focus(&self.focus)
                .when(self.connections_visible(window), |body| {
                    body.child(self.connection_list(cx))
                })
                .child(self.stage(cx)),
        );
        // Empty workspaces also route late native text commits through the input policy.
        if self.input.surface == Surface::Board {
            let view = cx.entity();
            root = root.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        let focus = view.read(cx).focus.clone();
                        window.handle_input(&focus, ElementInputHandler::new(bounds, view), cx);
                    },
                )
                .absolute()
                .size(px(0.)),
            );
        }
        if self.input.surface == Surface::Connection {
            root = root.child(self.connection_drawer(cx));
        }
        if self.input.new_session.is_some() {
            root = root.child(self.new_session_menu(window, cx));
        }
        if self.input.pasting.is_some() {
            root = root.child(self.paste_dialog(cx));
        }
        if self.input.closing.is_some() {
            root = root.child(self.close_dialog(cx));
        }
        root
    }
}

impl EntityInputHandler for Desktop {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let editor = self.input.editor(self.input.active_editor()?);
        let range = editor.byte_range(range);
        *actual = Some(editor.utf16_range(range.clone()));
        Some(editor.text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if let Some(target) = self.input.active_editor() {
            let editor = self.input.editor(target);
            Some(UTF16Selection {
                range: editor.utf16_selection(),
                reversed: editor.cursor < editor.anchor,
            })
        } else if self.input.terminal_enabled() {
            Some(UTF16Selection {
                range: 0..0,
                reversed: false,
            })
        } else {
            None
        }
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        if let Some(target) = self.input.active_editor() {
            let editor = self.input.editor(target);
            editor.marked.clone().map(|range| editor.utf16_range(range))
        } else if self.input.terminal_enabled() && !self.input.terminal_composition.is_empty() {
            Some(0..self.input.terminal_composition.encode_utf16().count())
        } else {
            None
        }
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.input.active_editor() {
            self.input.editor_mut(target).unmark();
            self.sync_find();
        }
        self.input.terminal_composition.clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit(range, text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.input.mark(range, text) {
            self.report_error(error);
        }
        if let Some(target) = self.input.active_editor()
            && let Some(selected) = selected
        {
            let editor = self.input.editor_mut(target);
            if let Some(marked) = &editor.marked {
                let prefix = editor.text[..marked.start].encode_utf16().count();
                let range = editor.byte_range(prefix + selected.start..prefix + selected.end);
                editor.anchor = range.start;
                editor.cursor = range.end;
            }
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if let Some(target) = self.input.active_editor() {
            let index = target.slot();
            let line = self.field_layouts[index].as_ref()?;
            let range = self.input.editor(target).byte_range(range);
            let origin = self.field_bounds[index].origin
                + point(
                    line.x_for_index(range.start) - self.field_offsets[index],
                    (self.field_bounds[index].size.height - px(22.)) / 2.,
                );
            Some(Bounds::new(
                origin,
                size(
                    (line.x_for_index(range.end) - line.x_for_index(range.start)).max(px(1.)),
                    px(22.),
                ),
            ))
        } else if self.input.terminal_enabled() {
            let session = self.sessions.get(self.active)?;
            let cursor = session.backend.model().lock().grid().cursor.point;
            Some(Bounds::new(
                self.bounds.origin
                    + point(
                        self.cell.width * cursor.column.0 as f32,
                        self.cell.height * cursor.line.0.max(0) as f32,
                    ),
                self.cell,
            ))
        } else {
            None
        }
    }

    fn character_index_for_point(
        &mut self,
        pos: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let target = self.input.active_editor()?;
        let index = target.slot();
        let byte = self.field_layouts[index].as_ref()?.closest_index_for_x(
            pos.x - self.field_bounds[index].left() + self.field_offsets[index],
        );
        Some(
            self.input.editor(target).text[..byte.min(self.input.editor(target).text.len())]
                .encode_utf16()
                .count(),
        )
    }
}

fn upsert_connection(
    settings: &mut Settings,
    editing: Option<usize>,
    connection: &Connection,
) -> usize {
    if let Some(index) = editing {
        settings.connections[index] = connection.clone();
        index
    } else {
        settings.connections.push(connection.clone());
        settings.connections.len() - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_updates_the_new_record_not_an_identical_existing_target() {
        let mut settings = Settings::default();
        let mut target = Connection {
            name: "work".into(),
            host: "example.org".into(),
            ..Default::default()
        };
        settings.connections.push(target.clone());
        let index = upsert_connection(&mut settings, None, &target);
        target.port = Some(2222);
        upsert_connection(&mut settings, Some(index), &target);
        assert_eq!(settings.connections.len(), 2);
        assert_eq!(settings.connections[0].port, None);
        assert_eq!(settings.connections[1], target);
    }
}
