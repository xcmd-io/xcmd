mod app;
mod package;
mod ui;

use std::io::{self, IsTerminal};
use std::time::Duration;

use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture) {
            let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
            disable_raw_mode()?;
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Err(error) = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen) {
            eprintln!("xcmd-cli: could not restore the screen: {error}");
        }
        if let Err(error) = disable_raw_mode() {
            eprintln!("xcmd-cli: could not restore terminal mode: {error}");
        }
    }
}

fn main() -> io::Result<()> {
    // Portable mode, as xcmd's, when it is next to an xcmd.portable.
    if let Ok(exe) = std::env::current_exe() {
        xcmd_core::config::init_portable(&exe);
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 2 && args[0] == "--plugin" && args[1] == "local" {
        xcmd_plugin_local::run();
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "plugin") {
        return package::run(&args[1..]).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
    }
    if args.len() == 1 && (args[0] == "--help" || args[0] == "-h") {
        println!("xcmd-cli: terminal interface for Cross Commander\n\nUsage: xcmd-cli\n       xcmd-cli plugin check|package … (plugin packages; see `xcmd-cli plugin`)\n\nTab switches panels; F9 or Alt+F1/F2 opens places; F10 quits.");
        return Ok(());
    }
    if !args.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown arguments; use --help",
        ));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "xcmd-cli requires an interactive terminal",
        ));
    }

    let mut app = app::App::new()?;
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    loop {
        app.poll();
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if app.key(key) {
                        break;
                    }
                }
                Event::Mouse(mouse) => {
                    let size = terminal.size()?;
                    ui::handle_mouse(
                        &mut app,
                        mouse,
                        ratatui::layout::Rect::new(0, 0, size.width, size.height),
                    );
                }
                _ => {}
            }
        }
    }
    Ok(())
}
