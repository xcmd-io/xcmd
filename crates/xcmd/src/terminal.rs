//! Interactive local and plugin-owned shells and their terminal screens.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use eframe::egui;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use wezterm_term::{
    Alert, AlertHandler, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind, Terminal,
    TerminalConfiguration, TerminalSize,
};
use xcmd_core::host::{PluginHost, Replies};
use xcmd_protocol::{Request, Response};

struct PluginPty {
    host: Arc<PluginHost>,
    replies: Replies,
    id: u64,
    finished: bool,
    data_seen: bool,
}

struct BufferedCommand {
    text: String,
    path: String,
    tab: u64,
}

#[derive(Debug)]
struct Config;

impl TerminalConfiguration for Config {
    fn color_palette(&self) -> wezterm_term::color::ColorPalette {
        Default::default()
    }
}

struct Alerts(mpsc::Sender<Alert>);

impl AlertHandler for Alerts {
    fn alert(&mut self, alert: Alert) {
        if self.0.send(alert).is_err() {
            eprintln!("xcmd: terminal alert receiver closed");
        }
    }
}

enum Output {
    Data(Vec<u8>),
    End(Result<(), String>),
    WriteError(String),
}

struct PtyWriter {
    input: mpsc::SyncSender<Vec<u8>>,
    output: mpsc::SyncSender<Output>,
    ctx: egui::Context,
}

impl Write for PtyWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.input
            .try_send(data.to_vec())
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "terminal input queue is full")
                }
                mpsc::TrySendError::Disconnected(_) => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "terminal input closed")
                }
            })
            .inspect_err(|error| {
                let _ = self.output.send(Output::WriteError(error.to_string()));
                self.ctx.request_repaint();
            })?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CmdPrompt {
    prefix: Vec<u8>,
    buffer: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SelectionPoint {
    row: isize,
    col: usize,
}

#[derive(Clone, Copy, Debug)]
struct Selection {
    anchor: SelectionPoint,
    end: SelectionPoint,
    alternate: bool,
}

impl Selection {
    fn bounds(self) -> (SelectionPoint, SelectionPoint) {
        (self.anchor.min(self.end), self.anchor.max(self.end))
    }

    fn columns(self, row: isize, cols: usize) -> Option<std::ops::Range<usize>> {
        let (start, end) = self.bounds();
        if row < start.row || row > end.row {
            return None;
        }
        let first = if row == start.row { start.col } else { 0 };
        let last = if row == end.row { end.col + 1 } else { cols };
        Some(first.min(cols)..last.min(cols))
    }

    fn text(self, screen: &wezterm_term::Screen, alternate: bool) -> Option<String> {
        if self.alternate != alternate {
            return None;
        }
        let (start, end) = self.bounds();
        let first = screen.stable_row_to_phys(start.row)?;
        let last = screen.stable_row_to_phys(end.row)?;
        let lines = screen.lines_in_phys_range(first..last + 1);
        let mut text = String::new();
        for (index, line) in lines.iter().enumerate() {
            let row = screen.phys_to_stable_row_index(first + index);
            let cols = self.columns(row, screen.physical_cols)?;
            let mut selected = String::new();
            for cell in line.visible_cells() {
                if cell.cell_index() < cols.end && cell.cell_index() + cell.width() > cols.start {
                    selected.push_str(cell.str());
                }
            }
            if row != end.row && !line.last_cell_was_wrapped() {
                text.push_str(selected.trim_end_matches(' '));
                text.push('\n');
            } else {
                text.push_str(&selected);
            }
        }
        Some(text)
    }
}

impl CmdPrompt {
    fn new(marker: &str) -> Self {
        Self {
            prefix: format!("\x1b]7;file://{marker}/").into_bytes(),
            buffer: Vec::new(),
        }
    }

    fn feed(&mut self, data: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(data);
        let mut paths = Vec::new();
        loop {
            let Some(start) = self
                .buffer
                .windows(self.prefix.len())
                .position(|w| w == self.prefix)
            else {
                let keep = self.buffer.len().min(self.prefix.len() - 1);
                self.buffer.drain(..self.buffer.len() - keep);
                break;
            };
            if start != 0 {
                self.buffer.drain(..start);
            }
            let body = self.prefix.len();
            let end = (body..self.buffer.len()).find_map(|i| {
                if self.buffer[i] == 7 {
                    Some((i, 1))
                } else if self.buffer[i] == 27 && self.buffer.get(i + 1) == Some(&b'\\') {
                    Some((i, 2))
                } else {
                    None
                }
            });
            let Some((end, terminator)) = end else {
                if self.buffer.len() > 32768 {
                    self.buffer.clear();
                }
                break;
            };
            if let Ok(path) = std::str::from_utf8(&self.buffer[body..end]) {
                paths.push(path.to_owned());
            }
            self.buffer.drain(..end + terminator);
        }
        paths
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // PowerShell is its name.
enum Shell {
    Plugin,
    PowerShell,
    Cmd,
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    fn detect(program: &Path) -> Result<Self, String> {
        let name = program
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match name.as_str() {
            "pwsh" | "powershell" => Ok(Self::PowerShell),
            "cmd" => Ok(Self::Cmd),
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            _ => Err(format!("Unsupported terminal shell: {}", program.display())),
        }
    }
}

fn shell_program() -> PathBuf {
    if let Some(program) = std::env::var_os("XCMD_SHELL").filter(|p| !p.is_empty()) {
        return program.into();
    }
    if cfg!(windows) {
        "powershell.exe".into()
    } else {
        std::env::var_os("SHELL")
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/bin/sh".into())
            .into()
    }
}

#[derive(Default)]
pub struct Capture {
    pub mouse: bool,
    pub keyboard: bool,
    shortcut: Option<(f64, egui::Event, bool)>,
}

impl Capture {
    /// Delay a short Ctrl+` until release so holding it never reaches the shell.
    pub fn shortcut(&mut self, ctx: &egui::Context) {
        let mut repaint_after = None;
        ctx.input_mut(|input| {
            if !input.focused {
                self.shortcut = None;
                return;
            }
            let now = input.time;
            let ctrl_held = input.modifiers.ctrl;
            let update = |capture: &mut Self| {
                if let Some((start, _, toggled)) = &mut capture.shortcut {
                    if ctrl_held && !*toggled && now - *start >= 0.6 {
                        capture.keyboard = !capture.keyboard;
                        *toggled = true;
                    }
                }
            };
            let mut events = Vec::with_capacity(input.events.len());
            for event in std::mem::take(&mut input.events) {
                update(self);
                match &event {
                    egui::Event::Key { key, physical_key, pressed, modifiers, .. }
                        if crate::keymap::is_backtick(*key, *physical_key) =>
                    {
                        if *pressed && modifiers.ctrl && !modifiers.alt && !modifiers.shift {
                            self.shortcut.get_or_insert((now, event.clone(), false));
                        } else if !pressed && self.shortcut.is_some() {
                            if let Some((_, event, false)) = self.shortcut.take() {
                                events.push(event);
                            }
                        } else {
                            events.push(event);
                        }
                    }
                    _ => events.push(event),
                }
            }
            update(self);
            if !ctrl_held {
                if let Some((_, event, handled)) = &mut self.shortcut {
                    if !*handled {
                        events.push(event.clone());
                        *handled = true;
                    }
                }
            }
            // Down by the name it was pressed as (layouts differ).
            if matches!(&self.shortcut, Some((_, egui::Event::Key { key, .. }, _)) if !input.key_down(*key)) {
                self.shortcut = None;
            }
            if let Some((start, _, false)) = self.shortcut {
                repaint_after = Some(Duration::from_secs_f64((0.6 - (now - start)).max(0.0)));
            }
            input.events = events;
        });
        if let Some(delay) = repaint_after {
            ctx.request_repaint_after(delay);
        }
    }
}

pub fn keyboard_event(event: &egui::Event) -> bool {
    matches!(event, egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Copy
        | egui::Event::Cut | egui::Event::Key { .. })
}

pub fn take_keyboard(ctx: &egui::Context) -> Vec<egui::Event> {
    ctx.input_mut(|input| {
        let mut events = Vec::new();
        input.events.retain(|event| {
            if keyboard_event(event) {
                events.push(event.clone());
                false
            } else {
                true
            }
        });
        events
    })
}

pub struct LocalTerminal {
    pub capture: Capture,
    mouse_buttons: Vec<MouseButton>,
    mouse_position: Option<egui::Pos2>,
    mouse_wheel: egui::Vec2,
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    plugin: Option<PluginPty>,
    terminal: Terminal,
    output: mpsc::Receiver<Output>,
    alerts: mpsc::Receiver<Alert>,
    shell: Shell,
    integration: Option<tempfile::TempDir>,
    marker: String,
    powershell_quiet_cd: bool,
    zsh_quiet_cd: bool,
    zsh_cd_ready: bool,
    zsh_cd_payload: Option<Vec<u8>>,
    zsh_deferred_input: Vec<egui::Event>,
    panel_deferred_input: Vec<egui::Event>,
    input: Option<mpsc::SyncSender<Vec<u8>>>,
    cmd_prompt: CmdPrompt,
    rows: u16,
    cols: u16,
    ready: bool,
    dirty: bool,
    closed: bool,
    pub cwd: Option<String>,
    pub pending: Option<String>,
    pub desired: Option<String>,
    buffered: Option<BufferedCommand>,
    buffered_running: Option<(u64, String)>,
    buffered_completed: Option<(u64, String, String)>,
    sent: Option<String>,
    pub error: Option<String>,
    scroll: isize,
    /// Lines of middle-button autoscroll not scrolled yet.
    autoscroll_lines: f32,
    selection: Option<Selection>,
    selection_anchor: Option<(SelectionPoint, bool)>,
    ctx: egui::Context,
    started: Instant,
    prompt_seen: bool,
    prompt_warning: bool,
    /// The row (stable: it keeps its number as the screen scrolls) of the
    /// shell's latest prompt, while the command after it is being typed.
    /// Cleared by Enter: what follows is the command's output.
    prompt_row: Option<isize>,
    /// A prompt was reported in this batch of output: its row is noted once
    /// the batch is on the screen (the cursor is on the prompt then).
    prompt_reported: bool,
    /// The size asked for while it keeps changing (a splitter dragged), and
    /// since when: the shell gets it once it has stayed the same a moment.
    /// Every resize makes the shell (ConPTY on Windows) draw its prompt
    /// again, which left copies of it behind.
    wanted_size: Option<((u16, u16), Instant)>,
    /// The shell has been given a size (the first one is applied at once).
    sized: bool,
    /// When the shell was last resized (not counting its first size): until
    /// its redraw is in, the prompt's row is found again after each batch
    /// of output; and resizes right after it wait for the size to settle.
    resized_at: Option<Instant>,
}

/// How long a new size must stay the same before the shell gets it.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);
/// How long after a resize the shell's redraw may still come.
const RESIZE_REDRAW: Duration = Duration::from_secs(1);

impl LocalTerminal {
    pub fn spawn_plugin(
        host: Arc<PluginHost>,
        path: &str,
        ctx: egui::Context,
    ) -> Result<Self, String> {
        let id = host.next_id();
        let replies = host
            .request(&Request::ShellOpen {
                id,
                path: path.into(),
                cols: 80,
                rows: 24,
            })
            .map_err(|e| format!("Cannot start plugin shell: {e}"))?;
        let (output_tx, output) = mpsc::sync_channel(32);
        let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let input_host = host.clone();
        let input_ctx = ctx.clone();
        let errors = output_tx.clone();
        thread::Builder::new()
            .name("xcmd-plugin-terminal-input".into())
            .spawn(move || {
                for bytes in input_rx {
                    for chunk in bytes.chunks(8192) {
                        if let Err(error) = input_host.send(&Request::ShellInput {
                            id,
                            data: STANDARD.encode(chunk),
                        }) {
                            let _ = errors.send(Output::WriteError(error.to_string()));
                            input_ctx.request_repaint();
                            return;
                        }
                    }
                }
            })
            .map_err(|e| format!("Cannot start terminal input worker: {e}"))?;
        let mut terminal = Terminal::new(
            TerminalSize::default(),
            Arc::new(Config),
            "xcmd",
            env!("CARGO_PKG_VERSION"),
            Box::new(PtyWriter {
                input: input_tx,
                output: output_tx,
                ctx: ctx.clone(),
            }),
        );
        let (alerts_tx, alerts) = mpsc::channel();
        terminal.set_notification_handler(Box::new(Alerts(alerts_tx)));
        Ok(Self {
            master: None,
            child: None,
            plugin: Some(PluginPty {
                host,
                replies,
                id,
                finished: false,
                data_seen: false,
            }),
            terminal,
            output,
            alerts,
            shell: Shell::Plugin,
            integration: None,
            marker: String::new(),
            powershell_quiet_cd: false,
            zsh_quiet_cd: false,
            zsh_cd_ready: false,
            zsh_cd_payload: None,
            zsh_deferred_input: Vec::new(),
            panel_deferred_input: Vec::new(),
            input: None,
            cmd_prompt: CmdPrompt::new("unused"),
            rows: 24,
            cols: 80,
            ready: false,
            dirty: false,
            closed: false,
            cwd: None,
            pending: None,
            desired: Some(path.into()),
            buffered: None,
            buffered_running: None,
            buffered_completed: None,
            sent: None,
            error: None,
            capture: Capture::default(),
            mouse_buttons: Vec::new(),
            mouse_position: None,
            mouse_wheel: egui::Vec2::ZERO,
            scroll: 0,
            autoscroll_lines: 0.0,
            selection: None,
            selection_anchor: None,
            ctx,
            started: Instant::now(),
            prompt_seen: false,
            prompt_warning: false,
            prompt_row: None,
            prompt_reported: false,
            wanted_size: None,
            sized: false,
            resized_at: None,
        })
    }

    pub fn spawn(dir: &str, ctx: egui::Context) -> Result<Self, String> {
        Self::spawn_shell(dir, ctx, shell_program())
    }

    pub(crate) fn spawn_shell(
        dir: &str,
        ctx: egui::Context,
        program: PathBuf,
    ) -> Result<Self, String> {
        let shell = Shell::detect(&program)?;
        let integration =
            tempfile::tempdir().map_err(|e| format!("Cannot create shell integration: {e}"))?;
        let marker = format!(
            "XCMD_{}",
            integration
                .path()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .replace('.', "_")
        );
        let mut cmd = CommandBuilder::new(program);
        cmd.cwd(dir);
        cmd.env("TERM", "xterm-256color");
        // Portable mode is xcmd's: an xcmd started in the shell uses its own.
        cmd.env_remove(xcmd_core::config::CONFIG_DIR_VAR);
        cmd.env_remove(xcmd_core::secrets::SECRETS_VAR);
        configure_shell(&mut cmd, shell, integration.path(), &marker)?;
        let size = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| format!("Cannot create terminal: {e:#}"))?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("Cannot read terminal: {e:#}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("Cannot write to terminal: {e:#}"))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("Cannot start shell: {e:#}"))?;
        drop(pair.slave);
        let (output_tx, output) = mpsc::sync_channel(32);
        let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let writer_output = output_tx.clone();
        let terminal_output = output_tx.clone();
        let writer_ctx = ctx.clone();
        thread::spawn(move || {
            for bytes in input_rx {
                if let Err(error) = writer.write_all(&bytes).and_then(|_| writer.flush()) {
                    let _ = writer_output.send(Output::WriteError(error.to_string()));
                    writer_ctx.request_repaint();
                    break;
                }
            }
        });
        let reader_ctx = ctx.clone();
        thread::spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        let _ = output_tx.send(Output::End(Ok(())));
                        reader_ctx.request_repaint();
                        break;
                    }
                    Ok(n) => {
                        if output_tx.send(Output::Data(buffer[..n].to_vec())).is_err() {
                            break;
                        }
                        reader_ctx.request_repaint();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = output_tx.send(Output::End(Err(e.to_string())));
                        reader_ctx.request_repaint();
                        break;
                    }
                }
            }
        });
        let terminal_writer = PtyWriter {
            input: input_tx.clone(),
            output: terminal_output,
            ctx: ctx.clone(),
        };
        let mut terminal = Terminal::new(
            TerminalSize::default(),
            Arc::new(Config),
            "xcmd",
            env!("CARGO_PKG_VERSION"),
            Box::new(terminal_writer),
        );
        if cfg!(windows) {
            terminal.enable_conpty_quirks();
        }
        let (alerts_tx, alerts) = mpsc::channel();
        terminal.set_notification_handler(Box::new(Alerts(alerts_tx)));
        ctx.request_repaint_after(Duration::from_secs(10));
        Ok(Self {
            master: Some(pair.master),
            child: Some(child),
            plugin: None,
            terminal,
            output,
            alerts,
            shell,
            integration: Some(integration),
            cmd_prompt: CmdPrompt::new(&marker),
            marker,
            powershell_quiet_cd: false,
            zsh_quiet_cd: false,
            zsh_cd_ready: false,
            zsh_cd_payload: None,
            zsh_deferred_input: Vec::new(),
            panel_deferred_input: Vec::new(),
            input: Some(input_tx),
            rows: 24,
            cols: 80,
            ready: false,
            dirty: false,
            closed: false,
            cwd: None,
            pending: None,
            desired: None,
            buffered: None,
            buffered_running: None,
            buffered_completed: None,
            sent: None,
            error: None,
            capture: Capture::default(),
            mouse_buttons: Vec::new(),
            mouse_position: None,
            mouse_wheel: egui::Vec2::ZERO,
            scroll: 0,
            autoscroll_lines: 0.0,
            selection: None,
            selection_anchor: None,
            ctx,
            started: Instant::now(),
            prompt_seen: false,
            prompt_warning: false,
            prompt_row: None,
            prompt_reported: false,
            wanted_size: None,
            sized: false,
            resized_at: None,
        })
    }

    pub fn poll(&mut self) -> Option<String> {
        let mut changed = None;
        for _ in 0..32 {
            let Some(plugin) = &mut self.plugin else {
                break;
            };
            if plugin.finished {
                break;
            }
            let response = match plugin.replies.recv_timeout(Duration::ZERO) {
                Ok(response) => response,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    plugin.finished = true;
                    self.closed = true;
                    self.error = Some("Plugin shell connection closed".into());
                    break;
                }
            };
            match response {
                Response::ShellData { data, .. } => {
                    if !plugin.data_seen {
                        plugin.data_seen = true;
                        self.started = Instant::now();
                        self.ctx.request_repaint_after(Duration::from_secs(10));
                    }
                    match (data.len() <= 16384).then(|| STANDARD.decode(data)) {
                        Some(Ok(bytes)) if bytes.len() <= 8192 => {
                            self.terminal.advance_bytes(bytes)
                        }
                        _ => {
                            plugin.host.cancel(plugin.id);
                            plugin.finished = true;
                            self.closed = true;
                            self.error = Some("Plugin sent invalid terminal output".into());
                        }
                    }
                }
                Response::ShellCwd { path, .. } => {
                    if let Some(path) = self.prompt(path) {
                        changed = Some(path);
                    }
                }
                Response::Done { .. } => {
                    plugin.finished = true;
                    self.closed = true;
                    self.error = Some("Terminal shell exited".into());
                }
                Response::Error { message, .. } => {
                    plugin.finished = true;
                    self.closed = true;
                    self.error = Some(message);
                }
                _ => {
                    plugin.host.cancel(plugin.id);
                    plugin.finished = true;
                    self.closed = true;
                    self.error = Some("Plugin sent an unexpected shell response".into());
                }
            }
            self.ctx.request_repaint();
        }
        let mut drained = 0;
        for _ in 0..32 {
            let Ok(event) = self.output.try_recv() else {
                break;
            };
            drained += 1;
            match event {
                Output::Data(bytes) => {
                    if self.shell == Shell::Cmd {
                        for path in self.cmd_prompt.feed(&bytes) {
                            if let Some(path) = self.prompt(path) {
                                changed = Some(path);
                            }
                        }
                    }
                    self.terminal.advance_bytes(bytes);
                }
                Output::End(Ok(())) => {
                    self.closed = true;
                    self.error = Some("Terminal shell exited".into());
                }
                Output::End(Err(e)) => {
                    self.closed = true;
                    self.error = Some(format!("Terminal read failed: {e}"));
                }
                Output::WriteError(e) => {
                    self.closed = true;
                    self.error = Some(format!("Terminal write failed: {e}"));
                }
            }
        }
        while let Ok(alert) = self.alerts.try_recv() {
            if let Alert::SetUserVar { name, value } = alert {
                if self.plugin.is_none() && name == self.marker {
                    if let Some(path) = self.prompt(value) {
                        changed = Some(path);
                    }
                    if self.closed && self.buffered.take().is_some() {
                        self.pending = None;
                        let error = self.error.get_or_insert_with(|| "Terminal shell exited".into());
                        error.push_str("; command was not run");
                    }
                } else if self.shell == Shell::PowerShell
                    && name == format!("{}_CD", self.marker)
                    && value == "ready"
                {
                    self.powershell_quiet_cd = true;
                } else if self.shell == Shell::Zsh && name == format!("{}_CD", self.marker) {
                    if value == "zsh" {
                        self.zsh_quiet_cd = true;
                    } else if value == "ready" && self.zsh_quiet_cd {
                        self.zsh_cd_ready = true;
                    } else if value == "input" && self.zsh_quiet_cd {
                        match self.zsh_cd_payload.take() {
                            Some(payload) => {
                                if let Err(e) = self.input.as_ref()
                                    .expect("local shell input")
                                    .try_send(payload)
                                {
                                    self.error = Some(format!("Cannot change shell directory: {e}"));
                                }
                            }
                            None => {
                                self.error = Some("Unexpected Zsh directory control request".into());
                            }
                        }
                    }
                }
            }
        }
        if self.sent.is_none() && !self.zsh_deferred_input.is_empty() {
            let events = std::mem::take(&mut self.zsh_deferred_input);
            if let Err(error) = self.input_now(&events) {
                self.error = Some(error);
            }
        }
        if drained == 32 {
            self.ctx.request_repaint();
        }
        if self.plugin.as_ref().is_none_or(|p| p.data_seen)
            && !self.prompt_seen
            && !self.prompt_warning
            && self.started.elapsed() >= Duration::from_secs(10)
        {
            self.prompt_warning = true;
            self.error = Some("Shell has not reported a prompt; terminal directory synchronization is unavailable".into());
        }
        if std::mem::take(&mut self.prompt_reported) {
            let cursor = self.terminal.cursor_pos();
            self.prompt_row = Some(self.terminal.screen().visible_row_to_stable_row(cursor.y));
        } else if self.resized_at.is_some_and(|at| at.elapsed() < RESIZE_REDRAW) {
            self.reanchor_prompt();
        }
        changed
    }

    /// A full-screen program (vim, less…) has the screen.
    pub fn full_screen(&self) -> bool {
        self.terminal.is_alt_screen_active()
    }

    /// How many rows the command being typed takes, from the prompt's row to
    /// the cursor (or the command's last row below it): more than one when
    /// a long command wraps or a command has several lines. One while a
    /// command runs, in a full-screen program, or without a known prompt.
    pub fn command_rows(&self) -> u16 {
        let Some(stable) = self.prompt_row else {
            return 1;
        };
        if self.terminal.is_alt_screen_active() {
            return 1;
        }
        let screen = self.terminal.screen();
        let Some(start) = screen.stable_row_to_phys(stable) else {
            return 1;
        };
        let end = content_bottom(screen, self.terminal.cursor_pos().y);
        command_rows_between(start, end)
    }

    fn prompt(&mut self, path: String) -> Option<String> {
        self.prompt_reported = true;
        if self.shell == Shell::Zsh {
            self.zsh_cd_ready = false;
        }
        if self.prompt_seen && !self.ready {
            self.dirty = false;
        }
        self.ready = true;
        self.prompt_seen = true;
        if path.is_empty() {
            return None;
        }
        self.cwd = Some(path.clone());
        let sent = self.sent.take();
        if let Some(sent) = &sent {
            if self.pending.as_ref() == Some(sent) {
                self.pending = None;
                if !self.same_directory(sent, &path) {
                    let suffix = if self.buffered.take().is_some() { "; command was not run" } else { "" };
                    self.error = Some(format!("Shell could not change directory to {sent}{suffix}"));
                }
            }
        }
        if sent.is_none() {
            if let Some((tab, original)) = self.buffered_running.take() {
                self.buffered_completed = Some((tab, original, path.clone()));
            }
        }
        sent.is_none().then_some(path)
    }

    pub fn queue_command(&mut self, path: String, tab: u64, text: String) -> Result<(), String> {
        if self.buffered.is_some() {
            return Err("A command is already waiting for the shell".into());
        }
        if self.dirty {
            return Err("Finish or clear the unfinished shell input before submitting a command".into());
        }
        if self.closed || self.plugin.as_ref().is_some_and(|plugin| plugin.finished) {
            return Err("Terminal shell has exited; restart the terminal".into());
        }
        self.pending = Some(path.clone());
        self.buffered = Some(BufferedCommand { text, path, tab });
        Ok(())
    }

    pub fn has_buffered_command(&self) -> bool {
        self.buffered.is_some()
    }

    pub fn buffered_command_active(&self) -> bool {
        self.buffered.is_some() || self.buffered_running.is_some() || self.buffered_completed.is_some()
    }

    pub fn cancel_buffered_command(&mut self) -> bool {
        self.buffered.take().is_some()
    }

    pub fn take_buffered_completion(&mut self) -> Option<(u64, String, String)> {
        self.buffered_completed.take()
    }

    pub fn run_buffered_command(&mut self) -> Result<(), String> {
        if !self.ready || self.dirty || self.pending.is_some() || self.sent.is_some() {
            return Ok(());
        }
        let Some(command) = self.buffered.take() else { return Ok(()) };
        if !self.cwd.as_deref().is_some_and(|cwd| self.same_directory(cwd, &command.path)) {
            return Err("Shell directory changed unexpectedly; command was not run".into());
        }
        // A plugin's shell gets Ctrl+Enter: the same as Enter unless it asks
        // for modified keys (the SQL console runs the command then, finished
        // with ; or not). Local shells may take it for something else.
        let modifiers = if self.plugin.is_some() { egui::Modifiers::CTRL } else { egui::Modifiers::NONE };
        self.input_now(&[
            egui::Event::Paste(command.text),
            egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers },
        ])?;
        self.buffered_running = Some((command.tab, command.path));
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), String> {
        if !self.ready || self.dirty {
            return Ok(());
        }
        let Some(path) = self.pending.clone() else {
            return Ok(());
        };
        if self
            .cwd
            .as_deref()
            .is_some_and(|cwd| self.same_directory(cwd, &path))
        {
            self.pending = None;
            return Ok(());
        }
        if self.shell == Shell::PowerShell && self.powershell_quiet_cd {
            let file = self.integration.as_ref().expect("local shell integration")
                .path().join("powershell-directory.txt");
            std::fs::write(file, path.as_bytes())
                .map_err(|e| format!("Cannot prepare terminal directory change: {e}"))?;
            self.terminal
                .key_down(KeyCode::Function(12), KeyModifiers::CTRL | KeyModifiers::ALT)
                .map_err(|e| format!("Cannot change shell directory: {e:#}"))?;
            self.ready = false;
            self.sent = Some(path);
            return Ok(());
        }
        if self.shell == Shell::Zsh && self.zsh_quiet_cd {
            if !self.zsh_cd_ready {
                return Ok(());
            }
            self.input.as_ref()
                .expect("local shell input")
                .try_send(xcmd_core::shell::QUIET_CD_KEY.as_bytes().to_vec())
                .map_err(|e| format!("Cannot change shell directory: {e}"))?;
            self.zsh_cd_payload = Some(
                format!("{}\n", STANDARD.encode(path.as_bytes())).into_bytes()
            );
            self.zsh_cd_ready = false;
            self.ready = false;
            self.sent = Some(path);
            return Ok(());
        }
        let encoded = STANDARD.encode(path.as_bytes());
        let decode = if cfg!(target_os = "macos") {
            "-D"
        } else {
            "-d"
        };
        let command = match self.shell {
            Shell::Plugin => {
                let plugin = self.plugin.as_ref().expect("plugin terminal transport");
                if plugin.finished { return Err("Plugin shell has exited; restart the terminal".into()); }
                plugin.host.send(&Request::ShellCd { id: plugin.id, path: path.clone() })
                    .map_err(|e| format!("Cannot change shell directory: {e}"))?;
                self.ready = false;
                self.sent = Some(path);
                return Ok(());
            }
            Shell::PowerShell => format!("Set-Location -LiteralPath ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))"),
            Shell::Bash | Shell::Zsh => format!(
                "__xcmd_dir=$(printf %s '{encoded}' | command base64 {decode}; printf .); cd -- \"${{__xcmd_dir%.}}\"; unset __xcmd_dir"
            ),
            Shell::Fish => format!(
                "set -l __xcmd_dir (printf %s '{encoded}' | command base64 {decode} | string collect -N); cd -- \"$__xcmd_dir\""
            ),
            Shell::Cmd => {
                if path.chars().any(char::is_control) || path.contains('"') {
                    return Err("Cannot synchronize this directory with cmd.exe".into());
                }
                let script = self.integration.as_ref().expect("local shell integration").path().join("change-directory.cmd");
                let old_cp = format!("{}_CP", self.marker);
                std::fs::write(
                    &script,
                    format!(
                        "@for /f \"tokens=2 delims=:\" %%C in ('chcp') do @set \"{old_cp}=%%C\"\r\n\
                         @chcp 65001 >nul || exit /b 1\r\n\
                         @cd /d \"{}\"\r\n\
                         @chcp %{old_cp}% >nul\r\n\
                         @set \"{old_cp}=\"\r\n",
                        path.replace('%', "%%")
                    ),
                )
                .map_err(|e| format!("Cannot prepare terminal directory change: {e}"))?;
                "\"%XCMD_TERMINAL_CD%\"".to_owned()
            }
        };
        self.dirty = true;
        self.terminal
            .send_paste(&command)
            .map_err(|e| format!("Cannot change shell directory: {e:#}"))?;
        self.terminal
            .key_down(KeyCode::Enter, KeyModifiers::NONE)
            .map_err(|e| format!("Cannot submit shell directory change: {e:#}"))?;
        self.ready = false;
        self.dirty = false;
        self.sent = Some(path);
        Ok(())
    }

    /// Resizes at once, unless the shell was resized less than
    /// [`RESIZE_SETTLE`] ago: then once the size asked for has stayed the
    /// same that long, so dragging a splitter resizes the shell when the
    /// drag pauses, not on every row.
    fn resize_settled(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        let size = (cols.max(1), rows.max(1));
        if size == (self.cols, self.rows) && self.sized {
            self.wanted_size = None;
            return Ok(());
        }
        let quiet = self.resized_at.is_none_or(|at| at.elapsed() >= RESIZE_SETTLE);
        if !self.sized || (quiet && self.wanted_size.is_none()) {
            self.wanted_size = None;
            return self.resize(size.0, size.1);
        }
        let since = match self.wanted_size {
            Some((wanted, since)) if wanted == size => since,
            _ => {
                let now = Instant::now();
                self.wanted_size = Some((size, now));
                now
            }
        };
        let waited = since.elapsed();
        if waited >= RESIZE_SETTLE {
            self.wanted_size = None;
            self.resize(size.0, size.1)
        } else {
            self.ctx.request_repaint_after(RESIZE_SETTLE - waited);
            Ok(())
        }
    }

    /// After a resize, the command being typed is wherever the shell has
    /// drawn it again: its prompt's row is taken as the first row of the
    /// cursor's line (a long command wraps onto the rows below it). The
    /// earlier row may now hold an old copy of the prompt, or other output.
    fn reanchor_prompt(&mut self) {
        if self.prompt_row.is_none() || self.terminal.is_alt_screen_active() {
            return;
        }
        let screen = self.terminal.screen();
        let mut start = screen.phys_row(self.terminal.cursor_pos().y);
        while start > 0
            && screen
                .lines_in_phys_range(start - 1..start)
                .first()
                .is_some_and(|line| line.last_cell_was_wrapped())
        {
            start -= 1;
        }
        self.prompt_row = Some(screen.phys_to_stable_row_index(start));
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if (cols, rows) != (self.cols, self.rows) {
            if let Some(master) = &self.master {
                master
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|e| format!("Cannot resize terminal: {e:#}"))?;
            } else if let Some(plugin) = &self.plugin {
                if !plugin.finished {
                    plugin
                        .host
                        .send(&Request::ShellResize {
                            id: plugin.id,
                            cols,
                            rows,
                        })
                        .map_err(|e| format!("Cannot resize plugin terminal: {e}"))?;
                }
            }
            self.terminal.resize(TerminalSize {
                rows: rows as usize,
                cols: cols as usize,
                ..Default::default()
            });
            if cols != self.cols {
                self.selection = None;
                self.selection_anchor = None;
            }
            self.cols = cols;
            self.rows = rows;
            // Not the first size: the shell had nothing to redraw then.
            if self.sized {
                self.resized_at = Some(Instant::now());
                self.reanchor_prompt();
            }
        }
        self.sized = true;
        Ok(())
    }

    fn same_directory(&self, a: &str, b: &str) -> bool {
        if self.plugin.is_some() {
            a == b
        } else {
            same_path(a, b)
        }
    }

    fn send_mouse(
        &mut self,
        kind: MouseEventKind,
        button: MouseButton,
        modifiers: egui::Modifiers,
        rect: egui::Rect,
        cell: egui::Vec2,
        first_row: i64,
    ) -> Result<(), String> {
        let pos = self.mouse_position.unwrap_or(rect.min) - rect.min;
        let col = (pos.x / cell.x).floor().clamp(0.0, self.cols.saturating_sub(1) as f32);
        let row = (pos.y / cell.y).floor() as i64 + first_row;
        self.terminal.mouse_event(MouseEvent {
            kind,
            button,
            x: col as usize,
            y: row.clamp(0, self.rows.saturating_sub(1) as i64),
            x_pixel_offset: pos.x.rem_euclid(cell.x) as isize,
            y_pixel_offset: pos.y.rem_euclid(cell.y) as isize,
            modifiers: key_modifiers(modifiers),
        }).map_err(|error| format!("Terminal mouse input failed: {error:#}"))
    }

    fn mouse_input(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        cell: egui::Vec2,
        first_row: i64,
    ) -> Result<(), String> {
        let (events, focused, modifiers, pointer) = ui.input(|input| {
            (input.events.clone(), input.focused, input.modifiers, input.pointer.latest_pos())
        });
        if !self.capture.mouse || !focused {
            for button in std::mem::take(&mut self.mouse_buttons) {
                self.send_mouse(MouseEventKind::Release, button, modifiers, rect, cell, first_row)?;
            }
            self.mouse_wheel = egui::Vec2::ZERO;
            return Ok(());
        }
        self.selection = None;
        self.selection_anchor = None;
        self.scroll = 0;
        if self.mouse_position.is_none() {
            self.mouse_position = pointer;
        }
        let over = |pos| rect.contains(pos) && ui.ctx().layer_id_at(pos) == Some(ui.layer_id());
        let mut wheel_consumed = false;
        for event in events {
            let (kind, button, modifiers) = match event {
                egui::Event::PointerMoved(pos) => {
                    self.mouse_position = Some(pos);
                    if !over(pos) && self.mouse_buttons.is_empty() {
                        continue;
                    }
                    (MouseEventKind::Move, MouseButton::None, modifiers)
                }
                egui::Event::PointerButton { pos, button, pressed, modifiers } => {
                    self.mouse_position = Some(pos);
                    let button = match button {
                        egui::PointerButton::Primary => MouseButton::Left,
                        egui::PointerButton::Middle => MouseButton::Middle,
                        egui::PointerButton::Secondary => MouseButton::Right,
                        _ => continue,
                    };
                    if pressed {
                        if !over(pos) {
                            continue;
                        }
                        if !self.mouse_buttons.contains(&button) {
                            self.mouse_buttons.push(button);
                        }
                    } else if self.mouse_buttons.contains(&button) {
                        self.mouse_buttons.retain(|held| *held != button);
                    } else {
                        continue;
                    }
                    (if pressed { MouseEventKind::Press } else { MouseEventKind::Release }, button, modifiers)
                }
                egui::Event::MouseWheel { unit, delta, modifiers, .. }
                    if self.mouse_position.is_some_and(over) => {
                    wheel_consumed = true;
                    let scale = match unit {
                        egui::MouseWheelUnit::Point => cell,
                        egui::MouseWheelUnit::Line => egui::Vec2::splat(1.0),
                        egui::MouseWheelUnit::Page => egui::vec2(1.0 / self.cols.max(1) as f32, 1.0 / self.rows.max(1) as f32),
                    };
                    self.mouse_wheel += delta / scale;
                    for (horizontal, amount) in [(true, self.mouse_wheel.x), (false, self.mouse_wheel.y)] {
                        let button = match (horizontal, amount > 0.0) {
                            (true, true) => MouseButton::WheelLeft(1),
                            (true, false) => MouseButton::WheelRight(1),
                            (false, true) => MouseButton::WheelUp(1),
                            (false, false) => MouseButton::WheelDown(1),
                        };
                        for _ in 0..amount.abs().floor() as usize {
                            self.send_mouse(MouseEventKind::Press, button, modifiers, rect, cell, first_row)?;
                        }
                    }
                    self.mouse_wheel.x = self.mouse_wheel.x.fract();
                    self.mouse_wheel.y = self.mouse_wheel.y.fract();
                    continue;
                }
                egui::Event::PointerGone => {
                    for button in std::mem::take(&mut self.mouse_buttons) {
                        self.send_mouse(MouseEventKind::Release, button, modifiers, rect, cell, first_row)?;
                    }
                    self.mouse_position = None;
                    continue;
                }
                _ => continue,
            };
            self.send_mouse(kind, button, modifiers, rect, cell, first_row)?;
        }
        if wheel_consumed {
            ui.input_mut(|input| input.events.retain(|event| !matches!(event, egui::Event::MouseWheel { .. })));
        }
        Ok(())
    }

    // Keep the pasted item and later keystrokes in order until startup or
    // an automatic directory change has finished.
    fn panel_input_waits(&self) -> bool {
        self.buffered.is_some() || !self.prompt_seen || self.sent.is_some()
            || (self.pending.is_some() && self.ready && !self.dirty)
    }

    pub fn input_from_panel(&mut self, events: &[egui::Event]) -> Result<(), String> {
        if self.closed {
            return Err("Terminal shell has exited; restart the terminal".into());
        }
        if self.panel_input_waits() || !self.panel_deferred_input.is_empty() {
            self.panel_deferred_input.extend_from_slice(events);
            return Ok(());
        }
        self.input(events)
    }

    pub fn flush_panel_input(&mut self) -> Result<(), String> {
        if self.panel_deferred_input.is_empty() {
            return Ok(());
        }
        if self.closed {
            self.panel_deferred_input.clear();
            return Err("Terminal shell exited before the selected item could be pasted".into());
        }
        if self.prompt_warning && !self.prompt_seen {
            self.panel_deferred_input.clear();
            return Err("Shell did not report a prompt; terminal input was not sent".into());
        }
        if !self.panel_input_waits() {
            let events = std::mem::take(&mut self.panel_deferred_input);
            self.input(&events)?;
        }
        Ok(())
    }

    pub fn input(&mut self, events: &[egui::Event]) -> Result<(), String> {
        if !self.panel_deferred_input.is_empty() {
            self.panel_deferred_input.extend_from_slice(events);
            return Ok(());
        }
        self.input_now(events)
    }

    fn input_now(&mut self, events: &[egui::Event]) -> Result<(), String> {
        let mut remaining = Vec::with_capacity(events.len());
        for event in events {
            let copy = matches!(event, egui::Event::Copy)
                || matches!(event, egui::Event::Key {
                    key: egui::Key::C, pressed: true, modifiers, ..
                } if modifiers.ctrl && modifiers.shift && !modifiers.alt && !modifiers.mac_cmd);
            if copy && !self.capture.keyboard {
                if let Some(text) = self
                    .selection
                    .and_then(|selection| {
                        selection.text(self.terminal.screen(), self.terminal.is_alt_screen_active())
                    })
                {
                    self.ctx.copy_text(text);
                    self.selection = None;
                    continue;
                }
            }
            remaining.push(event.clone());
        }
        if remaining.is_empty() && !events.is_empty() {
            return Ok(());
        }
        let events = remaining.as_slice();
        if self.shell == Shell::Zsh && self.sent.is_some() {
            self.zsh_deferred_input.extend_from_slice(events);
            return Ok(());
        }
        // Enter runs the command: what follows is its output, not the command
        // (Shift+Enter adds a line to it in PowerShell).
        if events.iter().any(|e| {
            matches!(e, egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. } if !modifiers.shift)
        }) {
            self.prompt_row = None;
        }
        if self.plugin.as_ref().is_some_and(|p| p.finished) {
            return Err("Terminal shell has exited; restart the terminal".into());
        }
        if self.plugin.is_some() && !self.prompt_seen {
            return Err("Plugin shell is still starting; wait for its prompt".into());
        }
        let reset_scroll = events.iter().any(|event| match event {
            egui::Event::Text(_)
            | egui::Event::Paste(_)
            | egui::Event::Copy
            | egui::Event::Cut => true,
            egui::Event::Key {
                key, pressed: true, modifiers, ..
            } => terminal_key(*key, *modifiers).is_some(),
            _ => false,
        });
        if reset_scroll {
            self.selection = None;
            self.selection_anchor = None;
        }
        let mut events = events.iter().peekable();
        while let Some(event) = events.next() {
            match event {
                egui::Event::Text(text) => {
                    self.dirty = true;
                    for ch in text.chars() {
                        self.terminal
                            .key_down(KeyCode::Char(ch), KeyModifiers::NONE)
                            .map_err(|e| format!("Terminal input failed: {e:#}"))?;
                    }
                }
                egui::Event::Paste(text) => {
                    self.dirty = true;
                    self.terminal
                        .send_paste(text)
                        .map_err(|e| format!("Terminal paste failed: {e:#}"))?;
                }
                egui::Event::Copy => {
                    self.terminal
                        .key_down(KeyCode::Char('c'), KeyModifiers::CTRL)
                        .map_err(|e| format!("Terminal input failed: {e:#}"))?;
                    self.ready = false;
                    self.dirty = false;
                }
                egui::Event::Cut => {
                    self.terminal
                        .key_down(KeyCode::Char('x'), KeyModifiers::CTRL)
                        .map_err(|e| format!("Terminal input failed: {e:#}"))?;
                    self.dirty = true;
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if let Some(code) = terminal_key(*key, *modifiers) {
                        if modifiers.alt
                            && !modifiers.ctrl
                            && !modifiers.mac_cmd
                            && matches!(code, KeyCode::Char(_))
                            && matches!(events.peek(), Some(egui::Event::Text(_)))
                        {
                            events.next();
                        }
                        self.terminal
                            .key_down(code, key_modifiers(*modifiers))
                            .map_err(|e| format!("Terminal input failed: {e:#}"))?;
                        if *key == egui::Key::Enter {
                            self.ready = false;
                            self.dirty = false;
                        } else {
                            self.dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if reset_scroll {
            self.scroll = 0;
        }
        Ok(())
    }

    /// The one-line terminal (`expanded`: filling the space it is given).
    /// For the tests; the app uses [`Self::show_lines`].
    #[cfg(all(test, windows))]
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        expanded: bool,
        focused: bool,
        theme: &crate::theme::Theme,
    ) -> egui::Response {
        self.show_lines(
            ui,
            if expanded { None } else { Some(1) },
            1,
            focused,
            theme,
            0.0,
            None,
        )
    }

    /// The terminal, `lines` rows high (None: filling the space it is
    /// given). One line shows the shell's current line, like a command line
    /// below the panels; more show that many rows, which is then also the
    /// shell's size. `grow`: show at least this many rows (a command that
    /// doesn't fit, see [`Self::command_rows`]) without changing the shell's
    /// size. `reserve_right`: room for inline buttons at the right edge.
    /// When filling the space, buttons get a top toolbar instead, leaving
    /// the terminal's full width available below it.
    #[allow(clippy::too_many_arguments)]
    pub fn show_lines(
        &mut self,
        ui: &mut egui::Ui,
        lines: Option<u16>,
        grow: u16,
        focused: bool,
        theme: &crate::theme::Theme,
        reserve_right: f32,
        attached: Option<(f32, f32)>,
    ) -> egui::Response {
        let font = font();
        let cell_w = ui.fonts_mut(|f| f.glyph_width(&font, 'M')).max(1.0);
        let cell_h = cell_height(ui);
        let available = ui.available_size();
        let shown = lines.map(|n| n.max(grow));
        let height = match shown {
            None => available.y,
            Some(n) => height_for_lines(ui, n),
        };
        // Several rows: shown like the full window (scrolling, from the
        // bottom of the content); one: the cursor's line.
        let expanded = shown != Some(1);
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(available.x, height),
            egui::Sense::click_and_drag(),
        );
        let toolbar_height = if lines.is_none() && reserve_right > 0.0 {
            line_height(ui).min(rect.height())
        } else {
            0.0
        };
        let reserve_right = if toolbar_height > 0.0 { 0.0 } else { reserve_right };
        let mut client = rect;
        client.min.y += toolbar_height;
        let cols = ((client.width() - 2.0 * SIDE_PADDING - reserve_right) / cell_w)
            .floor()
            .clamp(1.0, u16::MAX as f32) as u16;
        let rows = match lines {
            None => ((client.height() - 2.0 * LINE_PADDING) / cell_h)
                .floor()
                .clamp(1.0, u16::MAX as f32) as u16,
            Some(1) => self.rows,
            Some(n) => n,
        };
        if let Err(error) = self.resize_settled(cols, rows) {
            self.error = Some(error);
        }
        let painter = ui.painter().with_clip_rect(rect);
        crate::panel::outline(
            &painter,
            rect,
            attached,
            theme.panel,
            egui::Stroke::new(
                1.0,
                if focused || attached.is_some() {
                    theme.border_active
                } else {
                    theme.border
                },
            ),
        );
        if toolbar_height > 0.0 {
            painter.hline(client.x_range(), client.top(), egui::Stroke::new(1.0, theme.border));
        }
        if self.capture.mouse {
            self.scroll = 0;
        }
        let screen = self.terminal.screen();
        let cursor = self.terminal.cursor_pos();
        let alternate = self.terminal.is_alt_screen_active();
        if !self.capture.mouse && expanded && !alternate && response.hovered()
            && ui.input(|input| input.pointer.hover_pos().is_some_and(|pos| client.contains(pos)))
        {
            let delta = ui.input(|i| i.smooth_scroll_delta.y);
            let bottom = content_bottom(screen, cursor.y);
            let below_bottom = screen.scrollback_rows().saturating_sub(bottom + 1);
            if delta > 0.0 {
                self.scroll = self.scroll.saturating_add((delta / cell_h).ceil() as isize);
            } else if delta < 0.0 {
                self.scroll = self
                    .scroll
                    .saturating_sub((-delta / cell_h).ceil() as isize);
            }
            self.scroll = self.scroll.clamp(-(below_bottom as isize), bottom as isize);
        }
        // Middle-button autoscroll through the scrollback (when the program
        // running doesn't take the mouse itself).
        if !self.capture.mouse && expanded && !alternate {
            let bottom = content_bottom(screen, cursor.y);
            let below_bottom = screen.scrollback_rows().saturating_sub(bottom + 1);
            let can = bottom > 0 || below_bottom > 0;
            let d = crate::autoscroll::delta(ui, response.id, client, egui::Vec2b::new(false, can));
            self.autoscroll_lines -= d.y / cell_h;
            let lines = self.autoscroll_lines.trunc();
            self.autoscroll_lines -= lines;
            if lines != 0.0 {
                self.scroll = self.scroll.saturating_add(lines as isize).clamp(-(below_bottom as isize), bottom as isize);
            }
        }
        let count = match shown {
            None => rows as usize,
            Some(n) => n as usize,
        };
        let (start, end, padding) =
            displayed_rows(screen, cursor.y, expanded, alternate, count, self.scroll);
        let top = rect.bottom() - LINE_PADDING - count as f32 * cell_h;
        if self.capture.mouse || !self.mouse_buttons.is_empty() {
            let content = egui::Rect::from_min_max(
                egui::pos2(rect.left() + SIDE_PADDING, top + padding as f32 * cell_h),
                egui::pos2(rect.right() - SIDE_PADDING - reserve_right, rect.bottom() - LINE_PADDING),
            );
            let first_row = start as i64 - screen.phys_row(0) as i64;
            if let Err(error) = self.mouse_input(ui, content, egui::vec2(cell_w, cell_h), first_row) {
                self.error = Some(error);
            }
        }
        let screen = self.terminal.screen();
        let lines = screen.lines_in_phys_range(start..end);
        if self.selection.is_some_and(|selection| {
            let (first, last) = selection.bounds();
            selection.alternate != alternate
                || screen.stable_row_to_phys(first.row).is_none()
                || screen.stable_row_to_phys(last.row).is_none()
        }) {
            self.selection = None;
        }
        let text_left = rect.left() + SIDE_PADDING;
        let first_y = top + padding as f32 * cell_h;
        let pointer = ui.input(|input| input.pointer.interact_pos());
        let point = |pos: egui::Pos2| {
            let row = ((pos.y - first_y) / cell_h).floor() as isize;
            let row = row.clamp(0, end.saturating_sub(start + 1) as isize) as usize;
            let col = ((pos.x - text_left) / cell_w).floor().max(0.0) as usize;
            SelectionPoint {
                row: screen.phys_to_stable_row_index(start + row),
                col: col.min(cols as usize - 1),
            }
        };
        if !self.capture.mouse && end > start {
            if response.is_pointer_button_down_on()
                && ui.input(|input| input.pointer.primary_pressed())
            {
                if let Some(pos) = pointer.filter(|pos| {
                    client.contains(*pos) && pos.x >= text_left && pos.x < rect.right() - SIDE_PADDING - reserve_right
                }) {
                    self.selection = None;
                    self.selection_anchor = Some((point(pos), alternate));
                }
            }
            if response.dragged_by(egui::PointerButton::Primary)
                || response.drag_stopped_by(egui::PointerButton::Primary)
            {
                if let (Some((anchor, origin_alternate)), Some(pos)) =
                    (self.selection_anchor, pointer)
                {
                    if origin_alternate == alternate
                        && screen.stable_row_to_phys(anchor.row).is_some()
                    {
                        self.selection = Some(Selection {
                            anchor,
                            end: point(pos),
                            alternate,
                        });
                    }
                }
            }
        }
        if !ui.input(|input| input.pointer.primary_down()) {
            self.selection_anchor = None;
        }
        let current_line = screen
            .lines_in_phys_range(screen.phys_row(cursor.y)..screen.phys_row(cursor.y) + 1)
            .first()
            .map(|line| line.as_str().to_string())
            .unwrap_or_default();
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Terminal);
            node.set_label("Terminal");
            node.set_value(current_line);
        });
        let palette = self.terminal.palette();
        let colors = |attrs: &wezterm_term::CellAttributes| {
            let color = |c: wezterm_term::color::SrgbaTuple| {
                egui::Color32::from_rgba_unmultiplied(
                    (c.0 * 255.0) as u8,
                    (c.1 * 255.0) as u8,
                    (c.2 * 255.0) as u8,
                    (c.3 * 255.0) as u8,
                )
            };
            let mut fg = if attrs.foreground() == wezterm_term::color::ColorAttribute::Default {
                theme.text
            } else {
                color(palette.resolve_fg(attrs.foreground()))
            };
            let mut bg = if attrs.background() == wezterm_term::color::ColorAttribute::Default {
                theme.panel
            } else {
                color(palette.resolve_bg(attrs.background()))
            };
            if attrs.reverse() {
                std::mem::swap(&mut fg, &mut bg);
            }
            (fg, bg)
        };
        let mut readable_colors = std::collections::HashMap::new();
        for (row, line) in lines.iter().enumerate() {
            let row_y = top + (padding + row) as f32 * cell_h;
            for cell in line.visible_cells() {
                let (_, bg) = colors(cell.attrs());
                if bg != theme.panel {
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(text_left + cell.cell_index() as f32 * cell_w, row_y),
                            egui::vec2(cell_w * cell.width() as f32, cell_h),
                        ),
                        0.0,
                        bg,
                    );
                }
            }
            let selected = self
                .selection
                .and_then(|selection| {
                    selection.columns(screen.phys_to_stable_row_index(start + row), cols as usize)
                })
                .map(|mut range| {
                    for cell in line.visible_cells() {
                        let cell_end = cell.cell_index() + cell.width();
                        if cell.cell_index() < range.end && cell_end > range.start {
                            range.start = range.start.min(cell.cell_index());
                            range.end = range.end.max(cell_end);
                        }
                    }
                    range
                });
            if let Some(range) = &selected {
                painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(text_left + range.start as f32 * cell_w, row_y),
                        egui::pos2(text_left + range.end as f32 * cell_w, row_y + cell_h),
                    ),
                    0.0,
                    theme.selection,
                );
            }
            for cell in line.visible_cells() {
                let attrs = cell.attrs();
                let (mut fg, bg) = colors(attrs);
                let pos = rect.min
                    + egui::vec2(
                        SIDE_PADDING + cell.cell_index() as f32 * cell_w,
                        top - rect.top() + (padding + row) as f32 * cell_h,
                    );
                if !attrs.invisible() {
                    if selected.as_ref().is_some_and(|range| {
                        cell.cell_index() < range.end
                            && cell.cell_index() + cell.width() > range.start
                    }) {
                        fg = readable_foreground(fg, bg.blend(theme.selection), theme.text);
                    } else if attrs.background() == wezterm_term::color::ColorAttribute::Default
                        && !attrs.reverse()
                    {
                        fg = *readable_colors
                            .entry(fg)
                            .or_insert_with(|| readable_foreground(fg, bg, theme.text));
                    }
                    painter.text(
                        pos,
                        egui::Align2::LEFT_TOP,
                        cell.str(),
                        font.clone(),
                        fg,
                    );
                }
            }
        }
        let cursor_phys = screen.phys_row(cursor.y);
        if focused
            && cursor.visibility == Default::default()
            && cursor_phys >= start
            && cursor_phys < end
        {
            let pos = rect.min
                + egui::vec2(
                    SIDE_PADDING + cursor.x as f32 * cell_w,
                    top - rect.top() + (padding + cursor_phys - start) as f32 * cell_h,
                );
            painter.rect_stroke(
                egui::Rect::from_min_size(pos, egui::vec2(cell_w, cell_h)),
                0.0,
                egui::Stroke::new(1.0, theme.text),
                egui::StrokeKind::Inside,
            );
        }
        response
    }
}

/// Space above and below the terminal text inside its border.
const LINE_PADDING: f32 = 6.0;
/// Space left and right of the terminal text inside its border.
const SIDE_PADDING: f32 = 10.0;

fn font() -> egui::FontId {
    egui::FontId::monospace(14.0)
}

fn cell_height(ui: &egui::Ui) -> f32 {
    ui.fonts_mut(|f| f.row_height(&font())).max(1.0)
}

/// Height of the collapsed terminal line, including its padding.
pub fn line_height(ui: &egui::Ui) -> f32 {
    height_for_lines(ui, 1)
}

/// Height of the terminal `n` rows high, including its padding.
pub fn height_for_lines(ui: &egui::Ui, n: u16) -> f32 {
    rows_height(cell_height(ui), n)
}

/// The number of whole rows closest to `height` (at least one).
pub fn lines_for_height(ui: &egui::Ui, height: f32) -> u16 {
    rows_for(cell_height(ui), height)
}

/// Rows from `start` to `end` (physical rows), both included; one if `end`
/// is above `start` (the prompt's row has gone).
fn command_rows_between(start: usize, end: usize) -> u16 {
    if end < start {
        1
    } else {
        (end - start + 1).min(u16::MAX as usize) as u16
    }
}

fn rows_height(cell_h: f32, n: u16) -> f32 {
    n as f32 * cell_h + 2.0 * LINE_PADDING
}

fn rows_for(cell_h: f32, height: f32) -> u16 {
    ((height - 2.0 * LINE_PADDING) / cell_h)
        .round()
        .clamp(1.0, u16::MAX as f32) as u16
}

/// The terminal's frame with a message instead of a shell, in the same
/// position as the terminal's cursor line.
/// The terminal is `lines` rows high (None: filling the space). Returns the
/// frame's rectangle.
pub fn show_message_lines(
    ui: &mut egui::Ui,
    lines: Option<u16>,
    text: &str,
    theme: &crate::theme::Theme,
    attached: Option<(f32, f32)>,
) -> egui::Rect {
    let height = match lines {
        None => ui.available_height(),
        Some(n) => height_for_lines(ui, n),
    };
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let painter = ui.painter().with_clip_rect(rect);
    crate::panel::outline(
        &painter,
        rect,
        attached,
        theme.panel,
        egui::Stroke::new(1.0, if attached.is_some() { theme.border_active } else { theme.border }),
    );
    let cell_h = cell_height(ui);
    // A cell is the font's line box, whose capitals the font centers.
    let top = rect.bottom() - LINE_PADDING - cell_h;
    painter.text(
        egui::pos2(rect.left() + SIDE_PADDING, top),
        egui::Align2::LEFT_TOP,
        text,
        font(),
        theme.muted,
    );
    rect
}

fn displayed_rows(
    screen: &wezterm_term::Screen,
    cursor_y: i64,
    expanded: bool,
    alternate: bool,
    count: usize,
    scroll: isize,
) -> (usize, usize, usize) {
    let cursor = screen.phys_row(cursor_y);
    if !expanded {
        (cursor, cursor + 1, 0)
    } else {
        let end = if alternate {
            screen.scrollback_rows()
        } else {
            (content_bottom(screen, cursor_y) + 1)
                .saturating_add_signed(-scroll)
                .clamp(1, screen.scrollback_rows())
        };
        let start = end.saturating_sub(count);
        (start, end, count - (end - start))
    }
}

/// The lowest physical row the expanded view must show: the cursor's row,
/// or the last row below it with content. Full-screen programs move the
/// cursor around while drawing, and on Windows ConPTY does not report their
/// alternate screen, so following only the cursor would make the view jump.
fn content_bottom(screen: &wezterm_term::Screen, cursor_y: i64) -> usize {
    let cursor = screen.phys_row(cursor_y);
    screen
        .lines_in_phys_range(cursor + 1..screen.scrollback_rows())
        .iter()
        .rposition(|line| {
            line.visible_cells().any(|cell| {
                !cell.str().trim().is_empty()
                    || cell.attrs().background() != wezterm_term::color::ColorAttribute::Default
            })
        })
        .map_or(cursor, |index| cursor + 1 + index)
}

fn readable_foreground(
    foreground: egui::Color32,
    background: egui::Color32,
    fallback: egui::Color32,
) -> egui::Color32 {
    let contrast = |color| contrast_ratio(color, background);
    if contrast(foreground) >= 4.5 {
        return foreground;
    }
    let mix = |amount: f32| {
        let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * amount).round() as u8;
        egui::Color32::from_rgb(
            channel(foreground.r(), fallback.r()),
            channel(foreground.g(), fallback.g()),
            channel(foreground.b(), fallback.b()),
        )
    };
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..12 {
        let middle = (low + high) / 2.0;
        if contrast(mix(middle)) >= 4.5 {
            high = middle;
        } else {
            low = middle;
        }
    }
    mix(high)
}

fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f32 {
    fn luminance(color: egui::Color32) -> f32 {
        let channel = |value: u8| {
            let value = value as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
    }
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub(crate) fn same_path(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        let a = a.replace('/', "\\");
        let b = b.replace('/', "\\");
        if a.eq_ignore_ascii_case(&b) {
            return true;
        }
        match (long_windows_path(&a), long_windows_path(&b)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
            _ => false,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(windows)]
fn long_windows_path(path: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLongPathNameW(short: *const u16, long: *mut u16, length: u32) -> u32;
    }

    let path: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().chain(Some(0)).collect();
    // SAFETY: path is NUL-terminated; a null output buffer requests its required size.
    let size = unsafe { GetLongPathNameW(path.as_ptr(), std::ptr::null_mut(), 0) };
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0; size as usize];
    // SAFETY: buffer has the requested capacity, and both pointers remain valid.
    let written = unsafe { GetLongPathNameW(path.as_ptr(), buffer.as_mut_ptr(), size) };
    if written == 0 || written >= size {
        return None;
    }
    String::from_utf16(&buffer[..written as usize]).ok()
}

fn key_modifiers(modifiers: egui::Modifiers) -> KeyModifiers {
    let mut result = KeyModifiers::NONE;
    for (enabled, flag) in [
        (modifiers.ctrl, KeyModifiers::CTRL),
        (modifiers.alt, KeyModifiers::ALT),
        (modifiers.shift, KeyModifiers::SHIFT),
        (modifiers.mac_cmd, KeyModifiers::SUPER),
    ] {
        if enabled {
            result |= flag;
        }
    }
    result
}

fn terminal_key(key: egui::Key, modifiers: egui::Modifiers) -> Option<KeyCode> {
    use egui::Key;
    Some(match key {
        Key::Enter => KeyCode::Enter,
        Key::Tab => KeyCode::Tab,
        Key::Escape => KeyCode::Escape,
        Key::Backspace => KeyCode::Backspace,
        Key::Delete => KeyCode::Delete,
        Key::Insert => KeyCode::Insert,
        Key::ArrowUp => KeyCode::UpArrow,
        Key::ArrowDown => KeyCode::DownArrow,
        Key::ArrowLeft => KeyCode::LeftArrow,
        Key::ArrowRight => KeyCode::RightArrow,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
        Key::F1 => KeyCode::Function(1),
        Key::F2 => KeyCode::Function(2),
        Key::F3 => KeyCode::Function(3),
        Key::F4 => KeyCode::Function(4),
        Key::F5 => KeyCode::Function(5),
        Key::F6 => KeyCode::Function(6),
        Key::F7 => KeyCode::Function(7),
        Key::F8 => KeyCode::Function(8),
        Key::F9 => KeyCode::Function(9),
        Key::F10 => KeyCode::Function(10),
        Key::F11 => KeyCode::Function(11),
        Key::F12 => KeyCode::Function(12),
        Key::F13 => KeyCode::Function(13),
        Key::F14 => KeyCode::Function(14),
        Key::F15 => KeyCode::Function(15),
        Key::F16 => KeyCode::Function(16),
        Key::F17 => KeyCode::Function(17),
        Key::F18 => KeyCode::Function(18),
        Key::F19 => KeyCode::Function(19),
        Key::F20 => KeyCode::Function(20),
        Key::F21 => KeyCode::Function(21),
        Key::F22 => KeyCode::Function(22),
        Key::F23 => KeyCode::Function(23),
        Key::F24 => KeyCode::Function(24),
        Key::F25 => KeyCode::Function(25),
        Key::F26 => KeyCode::Function(26),
        Key::F27 => KeyCode::Function(27),
        Key::F28 => KeyCode::Function(28),
        Key::F29 => KeyCode::Function(29),
        Key::F30 => KeyCode::Function(30),
        Key::F31 => KeyCode::Function(31),
        Key::F32 => KeyCode::Function(32),
        Key::F33 => KeyCode::Function(33),
        Key::F34 => KeyCode::Function(34),
        Key::F35 => KeyCode::Function(35),
        _ if modifiers.ctrl || modifiers.alt || modifiers.mac_cmd => {
            let name = match key {
                Key::Space => " ",
                Key::Minus => "-",
                _ => key.symbol_or_name(),
            };
            let mut chars = name.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(ch.to_ascii_lowercase())
        }
        _ => return None,
    })
}

impl Drop for LocalTerminal {
    fn drop(&mut self) {
        let Some(child) = &mut self.child else { return };
        match child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(e) = child.kill() {
                    eprintln!("xcmd: cannot stop terminal shell: {e}");
                }
            }
            Err(e) => eprintln!("xcmd: cannot inspect terminal shell: {e}"),
        }
    }
}

fn configure_shell(
    cmd: &mut CommandBuilder,
    shell: Shell,
    dir: &Path,
    marker: &str,
) -> Result<(), String> {
    match shell {
        Shell::Plugin => return Err("Plugin shells are configured by their plugin".into()),
        Shell::PowerShell => {
            cmd.env("XCMD_TERMINAL_CD", dir.join("powershell-directory.txt"));
            let script = format!(
                "$global:__xcmd_prompt=(Get-Item function:prompt).ScriptBlock; function global:prompt {{ \
                 $text=& $global:__xcmd_prompt; \
                 $p=$ExecutionContext.SessionState.Path.CurrentLocation; $v=''; \
                 if ($p.Provider.Name -eq 'FileSystem') {{ $v=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($p.ProviderPath)) }}; \
                 [Console]::Write(\"$([char]27)]1337;SetUserVar={marker}=$v$([char]7)\"); $text }}; \
                 try {{ Import-Module PSReadLine -ErrorAction Stop; \
                 Set-PSReadLineKeyHandler -Chord 'Ctrl+Alt+F12' -ErrorAction Stop -ScriptBlock {{ \
                   try {{ $p=[Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes($env:XCMD_TERMINAL_CD)); \
                     Set-Location -LiteralPath $p -ErrorAction Stop \
                   }} catch {{ Write-Error $_ }}; \
                   [Microsoft.PowerShell.PSConsoleReadLine]::InvokePrompt() \
                 }}; \
                 [Console]::Write(\"$([char]27)]1337;SetUserVar={marker}_CD=cmVhZHk=$([char]7)\") \
                 }} catch {{ Write-Warning \"Quiet directory synchronization is unavailable: $_\" }}"
            );
            cmd.args(["-NoLogo", "-NoExit", "-Command", &script]);
        }
        Shell::Cmd => {
            cmd.args(["/d", "/v:off", "/q"]);
            cmd.env("PROMPT", format!("$E]7;file://{marker}/$P$E\\$P$G "));
            cmd.env("XCMD_TERMINAL_CD", dir.join("change-directory.cmd"));
        }
        Shell::Bash => {
            let script = xcmd_core::shell::bashrc(marker, cfg!(windows));
            let rc = dir.join("bashrc");
            std::fs::write(&rc, script)
                .map_err(|e| format!("Cannot prepare bash integration: {e}"))?;
            cmd.arg("--rcfile");
            cmd.arg(rc);
            cmd.arg("-i");
        }
        Shell::Zsh => {
            let original = std::env::var_os("ZDOTDIR")
                .or_else(|| std::env::var_os("HOME"))
                .unwrap_or_default();
            cmd.env("XCMD_ZDOTDIR", original);
            cmd.env("ZDOTDIR", dir);
            std::fs::write(dir.join(".zshenv"), xcmd_core::shell::ZSHENV)
                .map_err(|e| format!("Cannot prepare zsh integration: {e}"))?;
            cmd.env("XCMD_INTEGRATION_DIR", dir);
            let script = xcmd_core::shell::zshrc(marker);
            std::fs::write(dir.join(".zshrc"), script)
                .map_err(|e| format!("Cannot prepare zsh integration: {e}"))?;
            cmd.arg("-i");
        }
        Shell::Fish => {
            let script = xcmd_core::shell::fish_init(marker);
            cmd.args(["-i", "-C", &script]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn capture_shortcut_distinguishes_taps_holds_and_focus_loss() {
        capture_shortcut_with(egui::Key::Backtick);
        // The same key on a Slovak or Czech layout.
        capture_shortcut_with(egui::Key::Semicolon);
    }

    fn capture_shortcut_with(logical: egui::Key) {
        let ctx = egui::Context::default();
        let mut capture = Capture::default();
        let key = |pressed, repeat| egui::Event::Key {
            key: logical, physical_key: Some(egui::Key::Backtick), pressed, repeat,
            modifiers: egui::Modifiers::CTRL,
        };
        let frame = |capture: &mut Capture, time, mut events: Vec<egui::Event>, focused| {
            let mut short = Vec::new();
            events.insert(0, egui::Event::ModifiersChanged(egui::Modifiers::CTRL));
            ctx.run_ui(egui::RawInput {
                time: Some(time), events, focused,
                ..Default::default()
            }, |_| {
                capture.shortcut(&ctx);
                short = take_keyboard(&ctx);
                assert!(ctx.input(|input| !input.events.iter().any(keyboard_event)));
            }).drop_without_applying_deltas();
            short
        };
        assert!(frame(&mut capture, 0.0, vec![key(true, false)], true).is_empty());
        assert!(frame(&mut capture, 0.59, vec![key(true, true)], true).is_empty());
        assert!(!capture.keyboard);
        assert!(frame(&mut capture, 0.61, vec![], true).is_empty());
        assert!(capture.keyboard);
        frame(&mut capture, 1.4, vec![key(true, true), key(false, false)], true);
        assert!(capture.keyboard, "a held key toggles only once");
        frame(&mut capture, 2.0, vec![key(true, false)], true);
        assert_eq!(frame(&mut capture, 2.1, vec![key(false, false)], true).len(), 1);
        assert!(capture.keyboard, "a tap is forwarded without toggling capture");
        frame(&mut capture, 3.0, vec![key(true, false)], true);
        frame(&mut capture, 3.61, vec![], true);
        assert!(!capture.keyboard);
        frame(&mut capture, 3.7, vec![key(false, false)], true);
        frame(&mut capture, 4.0, vec![key(true, false)], true);
        frame(&mut capture, 4.1, vec![], false);
        frame(&mut capture, 5.0, vec![], true);
        assert!(!capture.keyboard, "losing focus cancels an unfinished hold");
        assert_eq!(frame(&mut capture, 6.0, vec![key(true, false), key(false, false)], true).len(), 1);
        let text = egui::Event::Text("x".into());
        assert_eq!(frame(&mut capture, 7.0, vec![
            key(true, false), key(false, false), text.clone(), key(true, false), key(false, false),
        ], true), vec![key(true, false), text, key(true, false)]);
    }

    #[cfg(windows)]
    #[test]
    fn expanded_controls_leave_the_full_terminal_width_below_the_toolbar() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(), ctx.clone(), "powershell.exe".into(),
        ).unwrap();
        let draw = |term: &mut LocalTerminal, events| {
            let mut geometry = (egui::Rect::NOTHING, egui::Vec2::ZERO, 0.0);
            let output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0))),
                events, ..Default::default()
            }, |ui| {
                geometry.0 = term.show_lines(ui, None, 1, true, &crate::theme::Theme::dark(), 124.0, None).rect;
                geometry.1 = egui::vec2(ui.fonts_mut(|f| f.glyph_width(&font(), 'M')), cell_height(ui));
                geometry.2 = line_height(ui);
            });
            (geometry, output)
        };
        let ((rect, cell, toolbar), output) = draw(&mut term, vec![]);
        output.drop_without_applying_deltas();
        assert_eq!(term.cols, ((rect.width() - 2.0 * SIDE_PADDING) / cell.x).floor() as u16);
        assert_eq!(term.rows, ((rect.height() - toolbar - 2.0 * LINE_PADDING) / cell.y).floor() as u16);
        term.terminal.advance_bytes(format!("\x1b[?1049h\x1b[1;{}HX", term.cols).as_bytes());
        let (_, output) = draw(&mut term, vec![]);
        let text = output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == "X" => Some(text.pos),
            _ => None,
        }).unwrap();
        assert!(text.x >= rect.right() - SIDE_PADDING - 2.0 * cell.x, "the last column must extend below the buttons");
        assert!(text.y >= rect.top() + toolbar, "terminal text must be below the toolbar");
        output.drop_without_applying_deltas();
        term.capture.mouse = true;
        let click = |pos, pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        };
        let header = egui::pos2(rect.right() - 15.0, rect.top() + toolbar / 2.0);
        let (_, output) = draw(&mut term, vec![egui::Event::PointerMoved(header), click(header, true)]);
        output.drop_without_applying_deltas();
        assert!(term.mouse_buttons.is_empty(), "toolbar clicks must not reach the shell");
        let (_, output) = draw(&mut term, vec![click(header, false)]);
        output.drop_without_applying_deltas();
        let client = egui::pos2(header.x, rect.top() + toolbar + LINE_PADDING + cell.y / 2.0);
        let (_, output) = draw(&mut term, vec![egui::Event::PointerMoved(client), click(client, true)]);
        output.drop_without_applying_deltas();
        assert_eq!(term.mouse_buttons, [MouseButton::Left], "the client below the buttons must accept terminal input");
    }

    #[cfg(windows)]
    #[test]
    fn mouse_capture_reports_cells_wheel_and_releases_but_not_toolbar_clicks() {
        struct Writer(mpsc::Sender<Vec<u8>>);
        impl Write for Writer {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.send(data.to_vec()).unwrap();
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(), ctx.clone(), "powershell.exe".into(),
        ).unwrap();
        let (sender, receiver) = mpsc::channel();
        term.terminal = Terminal::new(
            TerminalSize::default(), Arc::new(Config), "xcmd", "test", Box::new(Writer(sender)),
        );
        term.terminal.advance_bytes(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
        term.capture.mouse = true;
        let reserve = 124.0;
        let mut rect = egui::Rect::NOTHING;
        let mut cell = egui::Vec2::ZERO;
        let draw = |term: &mut LocalTerminal, events| {
            let mut geometry = (egui::Rect::NOTHING, egui::Vec2::ZERO);
            ctx.run_ui(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0))),
                events, ..Default::default()
            }, |ui| {
                geometry.0 = term.show_lines(ui, Some(4), 4, true, &crate::theme::Theme::dark(), reserve, None).rect;
                geometry.1 = egui::vec2(ui.fonts_mut(|f| f.glyph_width(&font(), 'M')), cell_height(ui));
                crate::app::wheel_zoom(ui.ctx(), &mut 0.0);
            }).drop_without_applying_deltas();
            geometry
        };
        for _ in 0..2 {
            (rect, cell) = draw(&mut term, vec![]);
        }
        let point = rect.min + egui::vec2(SIDE_PADDING + 2.25 * cell.x, LINE_PADDING + 1.25 * cell.y);
        let button = |pos, button, pressed| egui::Event::PointerButton {
            pos, button, pressed, modifiers: egui::Modifiers::CTRL,
        };
        let bytes = || {
            let mut output = Vec::new();
            while let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(100)) {
                output.extend(bytes);
            }
            output
        };
        bytes();
        draw(&mut term, vec![egui::Event::PointerMoved(point), button(point, egui::PointerButton::Primary, true)]);
        let output = String::from_utf8(bytes()).unwrap();
        assert!(output.contains("\x1b[<16;3;2M"), "{output:?} rect={rect:?} point={point:?} buttons={:?} grabbed={} position={:?} focused={}",
            term.mouse_buttons, term.terminal.is_mouse_grabbed(), term.mouse_position, ctx.input(|i| i.focused));
        let outside = egui::pos2(rect.right() + 10.0, point.y);
        draw(&mut term, vec![egui::Event::PointerMoved(outside), button(outside, egui::PointerButton::Primary, false)]);
        let output = String::from_utf8(bytes()).unwrap();
        assert!(output.contains("\x1b[<16;"), "{output:?} held={:?}", term.mouse_buttons);
        assert!(term.mouse_buttons.is_empty());
        assert!(term.selection.is_none());
        let toolbar = egui::pos2(rect.right() - 15.0, rect.top() + 10.0);
        draw(&mut term, vec![egui::Event::PointerMoved(toolbar), button(toolbar, egui::PointerButton::Primary, true)]);
        draw(&mut term, vec![button(toolbar, egui::PointerButton::Primary, false)]);
        assert!(bytes().is_empty(), "the capture controls must never become terminal clicks");
        draw(&mut term, vec![
            egui::Event::PointerMoved(point),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, 1.0),
                phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::CTRL,
            },
        ]);
        assert!(String::from_utf8(bytes()).unwrap().contains("\x1b[<80;3;2M"));
        draw(&mut term, vec![button(point, egui::PointerButton::Secondary, true)]);
        assert_eq!(ctx.zoom_factor(), 1.0, "captured Ctrl+wheel must not zoom xcmd");
        bytes();
        term.capture.mouse = false;
        draw(&mut term, vec![]);
        assert!(String::from_utf8(bytes()).unwrap().contains("\x1b[<2;3;2m"));
        assert!(term.mouse_buttons.is_empty());
        term.capture.keyboard = true;
        term.input(&[egui::Event::Key {
            key: egui::Key::Backtick, physical_key: None, pressed: true, repeat: false,
            modifiers: egui::Modifiers::CTRL,
        }]).unwrap();
        assert_eq!(bytes(), b"\0", "a short Ctrl+` must reach the captured terminal");
        term.input(&[egui::Event::Key {
            key: egui::Key::F13, physical_key: None, pressed: true, repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]).unwrap();
        assert!(!bytes().is_empty(), "extended function keys must reach the terminal");
    }

    #[test]
    fn cmd_prompt_accepts_split_sequences_and_literal_percent() {
        let mut prompt = CmdPrompt::new("xcmd");
        assert!(prompt.feed(b"text\x1b]7;file://xc").is_empty());
        assert!(prompt.feed(b"md/C:\\%PATH% & folder\x1b").is_empty());
        assert_eq!(prompt.feed(b"\\more"), ["C:\\%PATH% & folder"]);
    }

    #[test]
    fn collapsed_terminal_shows_the_cursor_row() {
        let mut terminal = Terminal::new(
            TerminalSize {
                rows: 4,
                cols: 40,
                ..Default::default()
            },
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(io::sink()),
        );
        terminal.advance_bytes(b"first\r\nsecond\r\nthird\x1b[2;1H");
        let screen = terminal.screen();
        let (row, _, _) = displayed_rows(screen, terminal.cursor_pos().y, false, false, 1, 0);
        assert!(screen.lines_in_phys_range(row..row + 1)[0]
            .as_str()
            .starts_with("second"));
    }

    #[test]
    fn expanded_view_shows_history_above_cursor_and_preserves_alternate_screen() {
        let mut terminal = Terminal::new(
            TerminalSize {
                rows: 4,
                cols: 40,
                ..Default::default()
            },
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(io::sink()),
        );
        terminal.advance_bytes(b"first\r\nsecond\r\nthird\x1b[2;1H");
        let screen = terminal.screen();
        let (start, end, padding) =
            displayed_rows(screen, terminal.cursor_pos().y, true, false, 4, 0);
        let lines = screen.lines_in_phys_range(start..end);
        assert_eq!(padding, 1);
        assert!(lines[0].as_str().starts_with("first"));
        assert!(lines[1].as_str().starts_with("second"));
        assert!(lines[2].as_str().starts_with("third"));
        let (start, end, _) = displayed_rows(screen, terminal.cursor_pos().y, true, false, 4, 1);
        assert_eq!(end - start, 2);
        assert!(screen.lines_in_phys_range(start..end)[1]
            .as_str()
            .starts_with("second"));
        let (start, end, _) = displayed_rows(screen, terminal.cursor_pos().y, true, false, 4, -1);
        assert!(screen.lines_in_phys_range(start..end)[2]
            .as_str()
            .starts_with("third"));
        let (start, end, padding) =
            displayed_rows(screen, terminal.cursor_pos().y, true, true, 4, 0);
        assert_eq!(padding, 0);
        assert!(screen.lines_in_phys_range(start..end)[2]
            .as_str()
            .starts_with("third"));
    }

    #[test]
    fn selection_copies_reversed_multiline_and_wide_cells() {
        let mut terminal = Terminal::new(
            TerminalSize {
                rows: 4,
                cols: 12,
                ..Default::default()
            },
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(io::sink()),
        );
        terminal.advance_bytes("A界B\r\nsecond\r\nthird".as_bytes());
        let screen = terminal.screen();
        let first = screen.phys_to_stable_row_index(screen.phys_row(0));
        let selection = Selection {
            anchor: SelectionPoint {
                row: first + 1,
                col: 2,
            },
            end: SelectionPoint { row: first, col: 2 },
            alternate: false,
        };
        assert_eq!(selection.text(screen, false).as_deref(), Some("界B\nsec"));
        assert_eq!(selection.text(screen, true), None);
        terminal.advance_bytes(b"\r\nfourth");
        assert_eq!(
            selection.text(terminal.screen(), false).as_deref(),
            Some("界B\nsec")
        );
    }

    #[test]
    fn selection_joins_soft_wrapped_lines() {
        let mut terminal = Terminal::new(
            TerminalSize {
                rows: 3,
                cols: 4,
                ..Default::default()
            },
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(io::sink()),
        );
        terminal.advance_bytes(b"abcdEF");
        let screen = terminal.screen();
        let first = screen.phys_to_stable_row_index(screen.phys_row(0));
        let selection = Selection {
            anchor: SelectionPoint { row: first, col: 1 },
            end: SelectionPoint {
                row: first + 1,
                col: 1,
            },
            alternate: false,
        };
        assert_eq!(selection.text(screen, false).as_deref(), Some("bcdEF"));
    }

    #[cfg(windows)]
    #[test]
    fn mouse_drag_copies_selection_and_ctrl_c_still_interrupts() {
        struct Capture(mpsc::Sender<Vec<u8>>);
        impl Write for Capture {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.send(data.to_vec()).unwrap();
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(),
            ctx.clone(),
            "powershell.exe".into(),
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        term.terminal = Terminal::new(
            TerminalSize {
                rows: 24,
                cols: 80,
                ..Default::default()
            },
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(Capture(sender)),
        );
        let mut rect = egui::Rect::NOTHING;
        let mut cell_w = 0.0;
        let mut cell_h = 0.0;
        let raw = |events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            events,
            ..Default::default()
        };
        ctx.run_ui(raw(vec![]), |ui| {
            rect = term.show(ui, true, true, &crate::theme::Theme::dark()).rect;
            cell_w = ui.fonts_mut(|f| f.glyph_width(&font(), 'M'));
            cell_h = cell_height(ui);
        })
        .drop_without_applying_deltas();
        term.terminal.advance_bytes(b"hello world");
        let start = egui::pos2(
            rect.left() + SIDE_PADDING + 1.25 * cell_w,
            rect.bottom() - LINE_PADDING - cell_h / 2.0,
        );
        let end = egui::pos2(rect.left() + SIDE_PADDING + 4.25 * cell_w, start.y);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(start), button(start, true)],
            vec![egui::Event::PointerMoved(end)],
            vec![button(end, false)],
        ] {
            ctx.run_ui(raw(events), |ui| {
                term.show(ui, true, true, &crate::theme::Theme::dark());
            })
            .drop_without_applying_deltas();
        }
        term.input(&[egui::Event::Key {
            key: egui::Key::ControlLeft,
            physical_key: Some(egui::Key::ControlLeft),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        }])
        .unwrap();
        assert!(term.selection.is_some(), "Ctrl must not clear the selection");
        let output = ctx.run_ui(raw(vec![]), |_ui| {
            term.input(&[egui::Event::Copy]).unwrap();
        });
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text == "ello")
        }));
        output.drop_without_applying_deltas();
        assert!(term.selection.is_none());

        term.terminal.advance_bytes(b"\r\nsecond\r\nthird");
        term.scroll = 1;
        ctx.run_ui(raw(vec![]), |ui| {
            term.show(ui, true, true, &crate::theme::Theme::dark());
        })
        .drop_without_applying_deltas();
        let start = egui::pos2(rect.left() + SIDE_PADDING + 0.25 * cell_w, start.y);
        let end = egui::pos2(rect.left() + SIDE_PADDING + 5.25 * cell_w, start.y);
        for events in [
            vec![egui::Event::PointerMoved(start), button(start, true)],
            vec![egui::Event::PointerMoved(end)],
            vec![button(end, false)],
        ] {
            ctx.run_ui(raw(events), |ui| {
                term.show(ui, true, true, &crate::theme::Theme::dark());
            })
            .drop_without_applying_deltas();
        }
        for key in [egui::Key::ControlLeft, egui::Key::ShiftLeft] {
            term.input(&[egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
            }])
            .unwrap();
        }
        assert!(term.selection.is_some(), "modifiers must not clear the selection");
        assert_eq!(term.scroll, 1, "modifiers must not scroll to the bottom");
        let output = ctx.run_ui(raw(vec![]), |_ui| {
            term.input(&[egui::Event::Key {
                key: egui::Key::C,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
            }])
            .unwrap();
        });
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text == "second")
        }));
        output.drop_without_applying_deltas();
        assert!(term.selection.is_none());
        let row = term
            .terminal
            .screen()
            .visible_row_to_stable_row(term.terminal.cursor_pos().y);
        let blank = SelectionPoint { row, col: 30 };
        term.selection = Some(Selection {
            anchor: blank,
            end: blank,
            alternate: false,
        });
        ctx.run_ui(raw(vec![]), |_ui| {
            term.input(&[egui::Event::Copy]).unwrap();
        })
        .drop_without_applying_deltas();
        assert!(receiver.try_recv().is_err());
        assert!(term.selection.is_none());
        term.input(&[egui::Event::Copy]).unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            b"\x03"
        );
    }

    #[test]
    fn terminal_colors_are_readable_on_both_themes() {
        let palette = wezterm_term::color::ColorPalette::default();
        for theme in [crate::theme::Theme::dark(), crate::theme::Theme::light()] {
            for color in &palette.colors.0 {
                let foreground = egui::Color32::from_rgb(
                    (color.0 * 255.0) as u8,
                    (color.1 * 255.0) as u8,
                    (color.2 * 255.0) as u8,
                );
                let adjusted = readable_foreground(foreground, theme.panel, theme.text);
                assert!(
                    contrast_ratio(adjusted, theme.panel) >= 4.5,
                    "{foreground:?} -> {adjusted:?}"
                );
                if contrast_ratio(foreground, theme.panel) >= 4.5 {
                    assert_eq!(adjusted, foreground);
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn terminal_widget_paints_only_the_cursor_row_when_collapsed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(),
            ctx.clone(),
            "powershell.exe".into(),
        )
        .unwrap();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        ctx.run_ui(input(), |ui| {
            term.show(ui, false, false, &crate::theme::Theme::dark());
        })
        .drop_without_applying_deltas();
        term.terminal
            .advance_bytes(b"first\r\nsecond\r\nthird\x1b[2;1H");
        let output = ctx.run_ui(input(), |ui| {
            term.show(ui, false, false, &crate::theme::Theme::dark());
        });
        let text: String = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.as_str()),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        assert!(text.contains("second"), "{text:?}");
        assert!(
            !text.contains("first") && !text.contains("third"),
            "{text:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn expanded_widget_keeps_cursor_line_at_same_height() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(),
            ctx.clone(),
            "powershell.exe".into(),
        )
        .unwrap();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        let bounds = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(600.0, 390.0));
        ctx.run_ui(input(), |ui| {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bounds));
            term.show(&mut child, false, true, &crate::theme::Theme::dark());
        })
        .drop_without_applying_deltas();
        term.terminal.advance_bytes(b"first\r\nsecond\x1b[2;1H");
        let draw = |term: &mut LocalTerminal, expanded: bool| {
            let rect = if expanded {
                bounds
            } else {
                egui::Rect::from_min_max(egui::pos2(0.0, 350.0), bounds.max)
            };
            let output = ctx.run_ui(input(), |ui| {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                if !expanded {
                    child.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                        term.show(ui, false, true, &crate::theme::Theme::dark());
                    });
                } else {
                    term.show(&mut child, true, true, &crate::theme::Theme::dark());
                }
            });
            let text: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((text.galley.job.text.clone(), text.pos.y)),
                    _ => None,
                })
                .collect();
            output.drop_without_applying_deltas();
            text
        };
        let collapsed = draw(&mut term, false);
        let expanded = draw(&mut term, true);
        let line_y = |lines: &[(String, f32)]| {
            lines
                .iter()
                .find_map(|(text, y)| text.contains('e').then_some(*y))
                .unwrap()
        };
        assert_eq!(line_y(&collapsed), line_y(&expanded));
        assert!(expanded
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<String>()
            .contains("first"));
        term.scroll = 1;
        term.input(&[]).unwrap();
        assert_eq!(term.scroll, 1);
        term.terminal.advance_bytes(b"\x1b[2J\x1b[1;1HMg");
        let theme = crate::theme::Theme::dark();
        let output = ctx.run_ui(input(), |ui| {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bounds));
            child.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                term.show(ui, false, true, &theme);
            });
        });
        let mut ink = egui::Rect::NOTHING;
        let mut cursor = None;
        for shape in &output.shapes {
            match &shape.shape {
                egui::Shape::Text(text) => ink |= text.visual_bounding_rect(),
                egui::Shape::Rect(rect) if rect.stroke.color == theme.text => {
                    cursor = Some(rect.rect)
                }
                _ => {}
            }
        }
        output.drop_without_applying_deltas();
        let offset = ink.center().y - cursor.unwrap().center().y;
        assert!((0.3..1.7).contains(&offset), "text offset: {offset}");
    }

    #[cfg(windows)]
    #[test]
    fn alt_key_does_not_duplicate_following_text_event() {
        struct Capture(mpsc::Sender<Vec<u8>>);
        impl Write for Capture {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0
                    .send(data.to_vec())
                    .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(),
            egui::Context::default(),
            "powershell.exe".into(),
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        term.terminal = Terminal::new(
            TerminalSize::default(),
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(Capture(sender)),
        );
        term.input(&[
            egui::Event::Key {
                key: egui::Key::X,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    alt: true,
                    ..Default::default()
                },
            },
            egui::Event::Text("x".into()),
        ])
        .unwrap();
        let mut captured = Vec::new();
        while captured.len() < 2 {
            captured.extend(receiver.recv_timeout(Duration::from_secs(2)).unwrap());
        }
        while let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(100)) {
            captured.extend(bytes);
        }
        assert_eq!(captured, b"\x1bx");
    }

    fn wait_for(terminal: &mut LocalTerminal, predicate: impl Fn(&LocalTerminal) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            terminal.poll();
            if predicate(terminal) {
                return;
            }
            if let Some(error) = &terminal.error {
                panic!("{error}");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let screen = terminal.terminal.screen();
        let text: Vec<_> = screen
            .lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
            .iter()
            .map(|line| line.as_str().to_string())
            .collect();
        panic!(
            "Timed out waiting for shell; cwd={:?}, ready={}, screen={text:?}",
            terminal.cwd, terminal.ready
        );
    }

    #[cfg(windows)]
    #[test]
    fn panel_paste_waits_for_startup_and_directory_sync_in_order() {
        struct Capture(mpsc::Sender<Vec<u8>>);
        impl Write for Capture {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.send(data.to_vec()).map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut term = LocalTerminal::spawn_shell(
            dir.path().to_str().unwrap(), egui::Context::default(), "powershell.exe".into(),
        ).unwrap();
        let (sender, receiver) = mpsc::channel();
        term.terminal = Terminal::new(TerminalSize::default(), Arc::new(Config), "xcmd", "test", Box::new(Capture(sender)));
        term.input_from_panel(&[egui::Event::Paste("file name".into())]).unwrap();
        term.input(&[egui::Event::Text("!".into())]).unwrap();
        assert!(receiver.try_recv().is_err());
        term.prompt_seen = true;
        term.ready = true;
        term.sent = Some("next".into());
        term.flush_panel_input().unwrap();
        assert!(receiver.try_recv().is_err());
        term.sent = None;
        term.flush_panel_input().unwrap();
        let mut output = Vec::new();
        while output.len() < b"file name!".len() {
            output.extend(receiver.recv_timeout(Duration::from_secs(2)).unwrap());
        }
        assert_eq!(output, b"file name!");

        term.pending = Some("next".into());
        term.dirty = true;
        term.input_from_panel(&[egui::Event::Paste(" more".into())]).unwrap();
        assert_eq!(receiver.recv_timeout(Duration::from_secs(2)).unwrap(), b" more");

        let path = dir.path().to_str().unwrap().to_owned();
        term.pending = None;
        term.dirty = false;
        term.ready = true;
        term.cwd = Some(path.clone());
        term.queue_command(path, 1, "echo test".into()).unwrap();
        term.pending = None;
        term.input_from_panel(&[egui::Event::Paste("next".into())]).unwrap();
        term.run_buffered_command().unwrap();
        term.flush_panel_input().unwrap();
        let mut output = Vec::new();
        while output.len() < b"echo test\rnext".len() {
            output.extend(receiver.recv_timeout(Duration::from_secs(2)).unwrap());
        }
        assert_eq!(output, b"echo test\rnext");

        term.prompt_seen = false;
        term.prompt_warning = false;
        term.input_from_panel(&[egui::Event::Paste("file".into())]).unwrap();
        term.prompt_warning = true;
        assert!(term.flush_panel_input().unwrap_err().contains("input was not sent"));
        assert!(term.panel_deferred_input.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn buffered_commands_sync_directory_and_keep_shell_state() {
        let base = tempfile::tempdir().unwrap();
        let first = base.path().join("first folder");
        let second = base.path().join("second folder");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(), egui::Context::default(), "powershell.exe".into(),
        ).unwrap();
        let run = |term: &mut LocalTerminal, path: &Path, text: &str| {
            term.queue_command(path.to_str().unwrap().to_owned(), 42, text.to_owned()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                term.poll();
                term.sync().unwrap();
                term.run_buffered_command().unwrap();
                if let Some(done) = term.take_buffered_completion() { return done; }
                if let Some(error) = &term.error { panic!("{error}"); }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("Timed out waiting for buffered command");
        };
        let first_done = run(&mut term, &first, "$global:XcmdTestValue = 'preserved'; Set-Content result.txt $PWD.Path");
        assert_eq!(first_done.0, 42);
        assert!(same_path(first_done.2.as_str(), first.to_str().unwrap()));
        assert!(same_path(std::fs::read_to_string(first.join("result.txt")).unwrap().trim(), first.to_str().unwrap()));
        let second_done = run(&mut term, &second, "Set-Content result.txt $global:XcmdTestValue");
        assert!(same_path(&second_done.2, second.to_str().unwrap()));
        assert_eq!(std::fs::read_to_string(second.join("result.txt")).unwrap().trim(), "preserved");
        let cd_done = run(&mut term, &second, "Set-Location ..");
        assert!(same_path(&cd_done.2, base.path().to_str().unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn buffered_command_is_not_run_if_directory_sync_fails() {
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("missing");
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(), egui::Context::default(), "powershell.exe".into(),
        ).unwrap();
        term.queue_command(missing.to_string_lossy().into_owned(), 1, "Set-Content should-not-exist.txt bad".into()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            term.poll();
            term.sync().unwrap();
            term.run_buffered_command().unwrap();
            if term.error.is_some() { break; }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(term.error.as_deref().is_some_and(|error| error.contains("command was not run")), "{:?}", term.error);
        assert!(!base.path().join("should-not-exist.txt").exists());
        assert!(!term.buffered_command_active());
    }

    #[cfg(windows)]
    #[test]
    fn buffered_command_waits_for_a_running_command() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().to_str().unwrap().to_owned();
        let mut term = LocalTerminal::spawn_shell(&path, egui::Context::default(), "powershell.exe".into()).unwrap();
        wait_for(&mut term, |term| term.ready);
        term.queue_command(path.clone(), 1, "Start-Sleep -Milliseconds 500; $global:XcmdQueue = 'done'".into()).unwrap();
        term.sync().unwrap();
        term.run_buffered_command().unwrap();
        term.queue_command(path.clone(), 1, "Set-Content queued.txt $global:XcmdQueue".into()).unwrap();
        assert!(term.queue_command(path, 1, "echo extra".into()).is_err());
        assert!(!base.path().join("queued.txt").exists());
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut completed = 0;
        while Instant::now() < deadline {
            term.poll();
            term.sync().unwrap();
            term.run_buffered_command().unwrap();
            if term.take_buffered_completion().is_some() { completed += 1; }
            if completed == 2 { break; }
            if let Some(error) = &term.error { panic!("{error}"); }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(completed, 2);
        assert_eq!(std::fs::read_to_string(base.path().join("queued.txt")).unwrap().trim(), "done");
    }

    #[cfg(windows)]
    #[test]
    fn returning_from_interactive_program_restores_directory_sync() {
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("after program");
        std::fs::create_dir(&target).unwrap();
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(),
            egui::Context::default(),
            "powershell.exe".into(),
        )
        .unwrap();
        term.terminal = Terminal::new(
            TerminalSize::default(),
            Arc::new(Config),
            "xcmd",
            "test",
            Box::new(io::sink()),
        );
        term.prompt(base.path().to_str().unwrap().to_owned());
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        term.input(&[
            key(egui::Key::Enter),
            key(egui::Key::ArrowDown),
            key(egui::Key::F10),
        ])
        .unwrap();
        term.pending = Some(target.to_str().unwrap().to_owned());
        term.sync().unwrap();
        assert!(term.sent.is_none(), "must wait for the program to return");
        term.prompt(base.path().to_str().unwrap().to_owned());
        term.sync().unwrap();
        assert_eq!(term.sent.as_deref(), target.to_str());
        term.prompt(target.to_str().unwrap().to_owned());
        assert!(
            term.pending.is_none(),
            "program input must not block synchronization"
        );
        assert!(same_path(
            term.cwd.as_deref().unwrap(),
            target.to_str().unwrap()
        ));
        term.input(&[egui::Event::Text("unfinished".into())])
            .unwrap();
        term.prompt(target.to_str().unwrap().to_owned());
        term.pending = Some(base.path().to_str().unwrap().to_owned());
        term.sync().unwrap();
        assert!(
            term.sent.is_none(),
            "prompt redraw must not discard unfinished input"
        );
        assert!(term.pending.is_some());
    }

    #[cfg(windows)]
    fn short_windows_path(path: &Path) -> String {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetShortPathNameW(long: *const u16, short: *mut u16, length: u32) -> u32;
        }

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: wide is NUL-terminated; a null output buffer requests its required size.
        let size = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        assert_ne!(size, 0, "{}", io::Error::last_os_error());
        let mut buffer = vec![0; size as usize];
        // SAFETY: buffer has the requested capacity, and both pointers remain valid.
        let written = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), size) };
        assert!(written > 0 && written < size, "{}", io::Error::last_os_error());
        String::from_utf16(&buffer[..written as usize]).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn powershell_sync_waits_until_command_finishes() {
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("quotes' ! %PATH% & \u{17d} folder");
        std::fs::create_dir(&target).unwrap();
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(),
            egui::Context::default(),
            "powershell.exe".into(),
        )
        .unwrap();
        wait_for(&mut term, |term| term.ready && term.powershell_quiet_cd);
        term.input(&[egui::Event::Text("Start-Sleep -Seconds 2".into())])
            .unwrap();
        term.pending = Some(target.to_str().unwrap().to_owned());
        term.sync().unwrap();
        assert!(term.ready);
        assert!(term.sent.is_none(), "must not overwrite unfinished input");
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        term.input(std::slice::from_ref(&enter)).unwrap();
        term.sync().unwrap();
        assert!(!term.ready);
        assert!(term.sent.is_none());
        wait_for(&mut term, |term| term.ready);
        term.sync().unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none());
        assert!(
            same_path(term.cwd.as_deref().unwrap(), target.to_str().unwrap()),
            "cwd={:?}, error={:?}",
            term.cwd,
            term.error
        );
        assert!(term.error.is_none(), "error={:?}", term.error);
        assert!(term.pending.is_none());
        let screen = term.terminal.screen();
        let output = screen
            .lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
            .iter()
            .map(|line| line.as_str().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!output.contains("Set-Location"), "sync was echoed: {output}");
        term.pending = Some(base.path().to_str().unwrap().to_owned());
        term.sync().unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none());
        assert!(same_path(term.cwd.as_deref().unwrap(), base.path().to_str().unwrap()));
        term.pending = Some(short_windows_path(&target));
        term.sync().unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none());
        assert!(same_path(term.cwd.as_deref().unwrap(), target.to_str().unwrap()));
        assert!(term.error.is_none(), "error={:?}", term.error);
        let missing = base.path().join("missing");
        term.pending = Some(missing.to_str().unwrap().to_owned());
        term.sync().unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none());
        assert!(same_path(term.cwd.as_deref().unwrap(), target.to_str().unwrap()));
        assert!(term.error.as_deref().is_some_and(|e| e.contains("Shell could not change directory")));
        term.error = None;
        let encoded = STANDARD.encode(base.path().to_str().unwrap());
        let command = format!("Set-Location -LiteralPath ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))");
        term.input(&[egui::Event::Paste(command), enter]).unwrap();
        wait_for(&mut term, |term| term.ready);
        assert!(same_path(
            term.cwd.as_deref().unwrap(),
            base.path().to_str().unwrap()
        ));
    }

    #[cfg(windows)]
    #[test]
    fn same_path_accepts_short_windows_names_without_matching_other_directories() {
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("long directory name");
        let other = base.path().join("another directory");
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(&other).unwrap();
        let short = short_windows_path(&target);
        let target = target.to_str().unwrap();
        assert!(same_path(&short, target), "short={short}, target={target}");
        assert!(!same_path(&short, other.to_str().unwrap()));
        assert!(!same_path(&short, base.path().join("missing").to_str().unwrap()));
        if short.eq_ignore_ascii_case(target) {
            eprintln!("Short names are unavailable on this volume");
        }
    }

    #[cfg(windows)]
    #[test]
    fn cmd_sync_handles_metacharacters() {
        let base = tempfile::tempdir().unwrap();
        let target = base
            .path()
            .join("percent%PATH% ! & \u{17d}lu\u{165} \u{1f600} folder");
        std::fs::create_dir(&target).unwrap();
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(),
            egui::Context::default(),
            "cmd.exe".into(),
        )
        .unwrap();
        wait_for(&mut term, |term| term.ready);
        term.input(&[
            egui::Event::Paste("chcp 437 >nul".into()),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ])
        .unwrap();
        wait_for(&mut term, |term| term.ready);
        term.pending = Some(target.to_str().unwrap().to_owned());
        term.sync().unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none());
        assert!(
            same_path(term.cwd.as_deref().unwrap(), target.to_str().unwrap()),
            "cwd={:?}, target={target:?}, error={:?}",
            term.cwd,
            term.error
        );
        assert!(term.pending.is_none());
        term.input(&[
            egui::Event::Paste("chcp".into()),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ])
        .unwrap();
        wait_for(&mut term, |term| {
            let screen = term.terminal.screen();
            screen
                .lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
                .iter()
                .any(|line| line.as_str().trim_end().ends_with("437"))
        });
    }

    #[test]
    fn remote_bash_changes_directory_without_echo_or_history() {
        let bash = PathBuf::from(if cfg!(windows) {
            r"C:\Program Files\Git\bin\bash.exe"
        } else {
            "/bin/bash"
        });
        if !bash.is_file() {
            eprintln!("Skipping remote Bash PTY test: bash unavailable");
            return;
        }
        struct StopChild(Box<dyn Child + Send + Sync>);
        impl Drop for StopChild {
            fn drop(&mut self) {
                if self.0.try_wait().unwrap().is_none() {
                    self.0.kill().unwrap();
                }
            }
        }
        for vi in [false, true] {
            let home = tempfile::tempdir().unwrap();
            if vi {
                let decode = if cfg!(target_os = "macos") { "-D" } else { "-d" };
                let bashrc = format!(
                    "set -o vi\n\
                     base64() {{ if [ \"${{1-}}\" = -d ]; then return 1; \
                     elif [ \"${{1-}}\" = -D ]; then shift; command base64 {decode} \"$@\"; \
                     else command base64 \"$@\"; fi; }}\n"
                );
                std::fs::write(home.path().join(".bashrc"), bashrc).unwrap();
            }
            let target = home.path().join("quiet ' quote $HOME");
            std::fs::create_dir(&target).unwrap();
            let target = target.to_str().unwrap().replace('\\', "/");
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut command = CommandBuilder::new(&bash);
            command.args(["-c", &xcmd_core::shell::remote_command("/", "test")]);
            command.cwd(home.path());
            command.env("TERM", "xterm-256color");
            command.env("HOME", home.path().to_str().unwrap().replace('\\', "/"));
            command.env("SHELL", "/bin/bash");
            let mut reader = pair.master.try_clone_reader().unwrap();
            let mut writer = pair.master.take_writer().unwrap();
            let mut child = StopChild(pair.slave.spawn_command(command).unwrap());
            drop(pair.slave);
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let mut bytes = [0; 8192];
                loop {
                    match reader.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(bytes[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(format!("PTY read error: {error}").into_bytes());
                            break;
                        }
                    }
                }
            });
            let mut cwd = xcmd_core::shell::Prompt::new("test");
            let mut control = xcmd_core::shell::Prompt::new("test_CD");
            let mut output = Vec::new();
            let mut quiet = false;
            if cfg!(windows) {
                // Raw PTY tests must answer ConPTY's inherited-cursor handshake.
                writer.write_all(b"\x1b[1;1R").unwrap();
                writer.flush().unwrap();
            }
            // Like the SFTP plugin, sends quiet input only after readline
            // printed the ready marker that follows the latest directory.
            let mut wait_ready = |stage: &str, output: &mut Vec<u8>, quiet: &mut bool| {
                let mut path = None;
                loop {
                    let bytes = rx
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap_or_else(|error| {
                            panic!(
                                "{stage}: {error}; child={:?}; {}",
                                child.0.try_wait().unwrap(),
                                String::from_utf8_lossy(output)
                            )
                        });
                    output.extend_from_slice(&bytes);
                    for piece in bytes.split_inclusive(|&b| b == 7 || b == b'\\') {
                        for value in control.feed(piece) {
                            match STANDARD.decode(value).unwrap().as_slice() {
                                b"bash" => *quiet = true,
                                b"ready" if path.is_some() => {
                                    return String::from_utf8(path.unwrap()).unwrap()
                                }
                                b"ready" => {}
                                other => panic!("Unexpected control {other:?}"),
                            }
                        }
                        if let Some(value) = cwd.feed(piece).pop() {
                            path = Some(STANDARD.decode(value).unwrap());
                        }
                    }
                }
            };
            wait_ready("Initial remote Bash prompt", &mut output, &mut quiet);
            assert!(
                quiet,
                "Bash must advertise its installed quiet binding: {}",
                String::from_utf8_lossy(&output)
            );
            let encoded = STANDARD.encode(&target);
            writer
                .write_all(&xcmd_core::shell::bash_cd(&target))
                .unwrap();
            writer.flush().unwrap();
            let path = wait_ready("Directory change prompt", &mut output, &mut quiet);
            assert!(path.ends_with("/quiet ' quote $HOME"), "{path}");
            if !cfg!(windows) {
                let newline = home.path().join("quiet newline\n");
                std::fs::create_dir(&newline).unwrap();
                writer
                    .write_all(&xcmd_core::shell::bash_cd(newline.to_str().unwrap()))
                    .unwrap();
                writer.flush().unwrap();
                let path = wait_ready("Newline directory prompt", &mut output, &mut quiet);
                assert!(path.ends_with("/quiet newline\n"), "{path:?}");
                writer.write_all(&xcmd_core::shell::bash_cd(&target)).unwrap();
                writer.flush().unwrap();
                let path = wait_ready("Return directory prompt", &mut output, &mut quiet);
                assert!(path.ends_with("/quiet ' quote $HOME"), "{path}");
            }
            writer
                .write_all(&xcmd_core::shell::bash_cd(&format!("{target}/missing")))
                .unwrap();
            writer.flush().unwrap();
            let path = wait_ready("Failed directory change prompt", &mut output, &mut quiet);
            assert!(path.ends_with("/quiet ' quote $HOME"), "{path}");
            writer
                .write_all(b"printf '\\nXCMD_RESULT=%s\\n' \"$PWD\"; history; exit\r")
                .unwrap();
            writer.flush().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(100)) {
                    output.extend_from_slice(&bytes);
                }
                assert!(Instant::now() < deadline, "Remote Bash did not exit");
            };
            assert!(status.success());
            drop(pair.master);
            while let Ok(bytes) = rx.recv_timeout(Duration::from_secs(1)) {
                output.extend_from_slice(&bytes);
            }
            let mut terminal = Terminal::new(
                TerminalSize {
                    rows: 24,
                    cols: 200,
                    ..Default::default()
                },
                Arc::new(Config),
                "xcmd",
                "test",
                Box::new(io::sink()),
            );
            terminal.advance_bytes(&output);
            let screen = terminal.screen();
            let output = screen
                .lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
                .iter()
                .map(|line| line.as_str().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                output.contains("XCMD_RESULT=") && output.contains("/quiet ' quote $HOME"),
                "{output}"
            );
            assert!(
                !output.contains(&encoded),
                "Control payload was echoed: {output}"
            );
            assert!(
                !output.contains("cd --"),
                "Directory command was echoed or added to history: {output}"
            );
            assert!(
                output.contains("No such file or directory"),
                "Directory errors must remain visible: {output}"
            );
        }
    }

    #[test]
    fn zsh_changes_directory_quietly_for_local_and_remote_shells() {
        if cfg!(windows) {
            return;
        }
        let zsh = ["/bin/zsh", "/usr/bin/zsh"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file());
        let Some(zsh) = zsh else {
            eprintln!("Skipping Zsh PTY test: zsh unavailable");
            return;
        };
        struct StopChild(Box<dyn Child + Send + Sync>);
        impl Drop for StopChild {
            fn drop(&mut self) {
                if self.0.try_wait().unwrap().is_none() {
                    self.0.kill().unwrap();
                }
            }
        }
        for remote in [false, true] {
            for vi in [false, true] {
                let home = tempfile::tempdir().unwrap();
                let integration = tempfile::tempdir().unwrap();
                let target = home.path().join("quotes ' $HOME \u{17d}\n");
                std::fs::create_dir(&target).unwrap();
                let decode = if cfg!(target_os = "macos") { "-D" } else { "-d" };
                let base64 = if vi {
                    format!(
                        "base64() {{ if [ \"${{1-}}\" = -d ]; then return 1; \
                         elif [ \"${{1-}}\" = -D ]; then shift; command base64 {decode} \"$@\"; \
                         else command base64 \"$@\"; fi; }}\n"
                    )
                } else {
                    String::new()
                };
                std::fs::write(
                    home.path().join(".zshrc"),
                    format!(
                        "PS1='TEST> '\nfunction original_init {{ printf CUSTOM_INIT; }}\n\
                         zle -N zle-line-init original_init\nbindkey -{}\n{base64}",
                        if vi { "v" } else { "e" },
                    ),
                ).unwrap();
                let mut command = CommandBuilder::new(&zsh);
                command.cwd(home.path());
                command.env("HOME", home.path());
                command.env("TERM", "xterm-256color");
                if remote {
                    command.env("SHELL", &zsh);
                    command.env("ZDOTDIR", home.path());
                    command.args(["-c", &xcmd_core::shell::remote_command(home.path().to_str().unwrap(), "test")]);
                } else {
                    configure_shell(&mut command, Shell::Zsh, integration.path(), "test").unwrap();
                    command.env("XCMD_ZDOTDIR", home.path());
                }
                let pair = native_pty_system().openpty(PtySize {
                    rows: 24,
                    cols: 200,
                    pixel_width: 0,
                    pixel_height: 0,
                }).unwrap();
                let mut reader = pair.master.try_clone_reader().unwrap();
                let mut writer = pair.master.take_writer().unwrap();
                let mut child = StopChild(pair.slave.spawn_command(command).unwrap());
                drop(pair.slave);
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let mut bytes = [0; 8192];
                    loop {
                        match reader.read(&mut bytes) {
                            Ok(0) => break,
                            Ok(n) if tx.send(bytes[..n].to_vec()).is_ok() => {}
                            _ => break,
                        }
                    }
                });
                let mut cwd = xcmd_core::shell::Prompt::new("test");
                let mut control = xcmd_core::shell::Prompt::new("test_CD");
                let mut output = Vec::new();
                let mut last_path = String::new();
                let mut advertised = false;
                let mut wait_control = |expected: &[u8], output: &mut Vec<u8>, last_path: &mut String| {
                    loop {
                        let bytes = rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|error| {
                            panic!("Zsh control {expected:?}: {error}; output={}", String::from_utf8_lossy(output))
                        });
                        output.extend_from_slice(&bytes);
                        for piece in bytes.split_inclusive(|&b| b == 7 || b == b'\\') {
                            for value in cwd.feed(piece) {
                                *last_path = String::from_utf8(STANDARD.decode(value).unwrap()).unwrap();
                            }
                            for value in control.feed(piece) {
                                let value = STANDARD.decode(value).unwrap();
                                if value == b"zsh" {
                                    advertised = true;
                                }
                                if value == expected {
                                    return;
                                }
                            }
                        }
                    }
                };
                wait_control(b"ready", &mut output, &mut last_path);
                assert!(output.windows(b"CUSTOM_INIT".len()).any(|s| s == b"CUSTOM_INIT"));
                if vi {
                    writer.write_all(b"\x1b").unwrap();
                    writer.flush().unwrap();
                    thread::sleep(Duration::from_millis(700));
                }
                for path in [&target, &home.path().join("missing"), &target] {
                    writer.write_all(xcmd_core::shell::QUIET_CD_KEY.as_bytes()).unwrap();
                    writer.flush().unwrap();
                    wait_control(b"input", &mut output, &mut last_path);
                    let payload = format!("{}\n", STANDARD.encode(path.to_str().unwrap()));
                    writer.write_all(payload.as_bytes()).unwrap();
                    writer.flush().unwrap();
                    wait_control(b"ready", &mut output, &mut last_path);
                    assert_eq!(last_path, target.to_str().unwrap());
                }
                drop(wait_control);
                assert!(advertised, "Zsh must advertise quiet directory control");
                if vi {
                    writer.write_all(b"i").unwrap();
                }
                writer.write_all(b"print -r -- XCMD_RESULT:$PWD; fc -l; exit\r").unwrap();
                writer.flush().unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Some(status) = child.0.try_wait().unwrap() {
                        assert!(status.success());
                        break;
                    }
                    if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(100)) {
                        output.extend_from_slice(&bytes);
                    }
                    assert!(Instant::now() < deadline, "Zsh did not exit");
                }
                drop(pair.master);
                while let Ok(bytes) = rx.recv_timeout(Duration::from_secs(1)) {
                    output.extend_from_slice(&bytes);
                }
                let mut terminal = Terminal::new(
                    TerminalSize { rows: 24, cols: 200, ..Default::default() },
                    Arc::new(Config),
                    "xcmd",
                    "test",
                    Box::new(io::sink()),
                );
                terminal.advance_bytes(&output);
                let screen = terminal.screen();
                let text = screen
                    .lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
                    .iter()
                    .map(|line| line.as_str().to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(text.contains("XCMD_RESULT:") && text.contains("quotes ' $HOME"), "{text}");
                assert!(!text.contains(&STANDARD.encode(target.to_str().unwrap())), "{text}");
                assert!(!text.contains("cd --"), "{text}");
                assert!(
                    text.to_lowercase().contains("no such file or directory"),
                    "remote={remote}, vi={vi}; screen={text}; raw={:?}",
                    String::from_utf8_lossy(&output)
                );
            }
        }
    }

    #[test]
    fn local_zsh_sync_waits_for_the_widget_and_preserves_input() {
        if cfg!(windows) {
            return;
        }
        let Some(zsh) = ["/bin/zsh", "/usr/bin/zsh"].into_iter()
            .map(PathBuf::from).find(|path| path.is_file()) else {
            eprintln!("Skipping local Zsh test: zsh unavailable");
            return;
        };
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("quotes ' $HOME \u{17d}\n");
        std::fs::create_dir(&target).unwrap();
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(), egui::Context::default(), zsh,
        ).unwrap();
        wait_for(&mut term, |term| term.ready && term.zsh_quiet_cd && term.zsh_cd_ready);
        term.input(&[egui::Event::Text("unfinished".into())]).unwrap();
        term.pending = Some(target.to_str().unwrap().to_owned());
        term.sync().unwrap();
        assert!(term.sent.is_none(), "must not overwrite unfinished input");
        term.input(&[egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]).unwrap();
        wait_for(&mut term, |term| term.ready && term.zsh_cd_ready);
        term.sync().unwrap();
        term.input(&[egui::Event::Text("print buffered".into())]).unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none() && term.zsh_cd_ready);
        assert_eq!(term.cwd.as_deref(), target.to_str());
        assert!(term.error.is_none(), "error={:?}", term.error);
        assert!(term.pending.is_none());
        wait_for(&mut term, |term| {
            let screen = term.terminal.screen();
            screen.lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
                .iter().any(|line| line.as_str().contains("print buffered"))
        });
        let screen = term.terminal.screen();
        let output = screen
            .lines_in_phys_range(0..screen.scrollback_rows() + screen.physical_rows)
            .iter()
            .map(|line| line.as_str().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!output.contains(&STANDARD.encode(target.to_str().unwrap())), "{output}");
        assert!(!output.contains("__xcmd_dir"), "{output}");
        assert!(output.contains("print buffered"), "{output}");
    }

    #[cfg(windows)]
    #[test]
    fn bash_sync_handles_metacharacters() {
        let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        if !bash.is_file() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("quotes' ! %PATH% & folder");
        std::fs::create_dir(&target).unwrap();
        let mut term = LocalTerminal::spawn_shell(
            base.path().to_str().unwrap(),
            egui::Context::default(),
            bash,
        )
        .unwrap();
        wait_for(&mut term, |term| term.ready);
        term.pending = Some(target.to_str().unwrap().to_owned());
        term.sync().unwrap();
        wait_for(&mut term, |term| term.ready && term.sent.is_none());
        assert!(
            same_path(term.cwd.as_deref().unwrap(), target.to_str().unwrap()),
            "cwd={:?}, error={:?}",
            term.cwd,
            term.error
        );
    }
}

#[cfg(test)]
mod size_tests {
    use super::{command_rows_between, rows_for, rows_height, LINE_PADDING};

    #[test]
    fn command_rows_count_from_the_prompt() {
        assert_eq!(command_rows_between(10, 10), 1);
        assert_eq!(command_rows_between(10, 13), 4);
        assert_eq!(command_rows_between(10, 9), 1);
    }

    #[test]
    fn heights_and_rows_round_trip() {
        let cell = 17.0;
        assert_eq!(rows_height(cell, 1), cell + 2.0 * LINE_PADDING);
        for n in [1, 2, 7, 40] {
            assert_eq!(rows_for(cell, rows_height(cell, n)), n);
        }
        // Dragging snaps to the nearest whole row, never below one.
        assert_eq!(rows_for(cell, rows_height(cell, 3) + 8.0), 3);
        assert_eq!(rows_for(cell, rows_height(cell, 3) + 9.0), 4);
        assert_eq!(rows_for(cell, 0.0), 1);
        assert_eq!(rows_for(cell, -50.0), 1);
    }
}
