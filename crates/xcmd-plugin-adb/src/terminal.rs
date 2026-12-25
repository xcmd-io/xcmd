//! A device's terminal: the device's own shell (`adb shell`), in a
//! pseudo-terminal, in the panel's folder.
//!
//! With the device's `shell_v2` feature, its packets carry input, output
//! and the window's size (`shell,v2,pty:`); older devices get a plain
//! stream (`shell:`) and keep their first size.
//!
//! The shell (Android's mksh) reports its folder at every prompt, as
//! xcmd's other shells do (`ESC ] 1337 ; SetUserVar=XCMD_SHELL=<base64> BEL`),
//! from a startup file that reads the device's own mkshrc first and then
//! removes itself. The panel follows it; when the panel moves, `cd` is
//! typed at the prompt.

use std::io;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use xcmd_plugin_kit::{send, Failure, Job, Result};
use xcmd_protocol::{code, Request, Response};

use crate::adb;

/// The report's name.
const MARKER: &str = "XCMD_SHELL";

/// The shell_v2 packets' kinds.
const STDIN: u8 = 0;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const EXIT: u8 = 3;
const WINDOW: u8 = 5;

/// The command that starts the device's shell in `folder` (else its home),
/// reporting its folder at each prompt.
pub fn command(folder: &str) -> String {
    // mksh's PS1: a character followed by a carriage return at its start
    // marks what is between two of them as not printed (the report), as
    // the device's own PS1 may do already.
    let rc = format!(
        "[ -r /system/etc/mkshrc ] && . /system/etc/mkshrc\n\
         rm -f \"$XCMD_RC\"\n\
         __xcmd_cwd() {{ printf '\\033]1337;SetUserVar={MARKER}=%s\\007' \"$(printf %s \"$PWD\" | base64 2>/dev/null | tr -d '\\n')\"; }}\n\
         __xcmd_cr=$(printf '\\r_'); __xcmd_cr=${{__xcmd_cr%_}}\n\
         __xcmd_d=$(printf '\\001_'); __xcmd_d=${{__xcmd_d%_}}\n\
         case \"$PS1\" in ?\"$__xcmd_cr\"*) __xcmd_d=${{PS1%\"${{PS1#?}}\"}}; PS1=${{PS1#??}};; esac\n\
         PS1=\"$__xcmd_d$__xcmd_cr$__xcmd_d\\$(__xcmd_cwd)$__xcmd_d${{PS1:-\\$ }}\"\n"
    );
    format!(
        "cd {} 2>/dev/null || cd /sdcard 2>/dev/null; export XCMD_RC=/data/local/tmp/.xcmd-rc-$$; \
         cat > \"$XCMD_RC\" <<'XCMD_RC'\n{rc}XCMD_RC\n\
         ENV=\"$XCMD_RC\" exec sh -i",
        adb::quote(folder)
    )
}

/// A shell_v2 packet.
fn packet(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + data.len());
    out.push(kind);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// The window's size, as shell_v2 sends it.
fn window(cols: u16, rows: u16) -> Vec<u8> {
    packet(WINDOW, format!("{rows}x{cols},0x0\0").as_bytes())
}

/// shell_v2 packets as they come, in pieces.
#[derive(Default)]
struct Packets {
    buffer: Vec<u8>,
}

impl Packets {
    /// The whole packets in what came so far.
    fn feed(&mut self, data: &[u8]) -> Vec<(u8, Vec<u8>)> {
        self.buffer.extend_from_slice(data);
        let mut out = Vec::new();
        while self.buffer.len() >= 5 {
            let length = u32::from_le_bytes([self.buffer[1], self.buffer[2], self.buffer[3], self.buffer[4]]) as usize;
            if self.buffer.len() < 5 + length {
                break;
            }
            let kind = self.buffer[0];
            out.push((kind, self.buffer[5..5 + length].to_vec()));
            self.buffer.drain(..5 + length);
        }
        out
    }
}

fn failed(error: io::Error) -> Failure {
    Failure::new("shell", format!("The device's shell: {error}"))
}

/// Output to the terminal, and the folder it reports.
fn output(id: u64, serial: &str, data: &[u8], prompt: &mut xcmd_core::shell::Prompt) {
    for chunk in data.chunks(8192) {
        send(Response::ShellData { id, data: base64::engine::general_purpose::STANDARD.encode(chunk) });
    }
    for value in prompt.feed(data) {
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(value) else { continue };
        let Ok(path) = String::from_utf8(decoded) else { continue };
        if path.starts_with('/') {
            send(Response::ShellCwd { id, path: format!("/{serial}{}", path.trim_end_matches('/')) });
        }
    }
}

/// Runs device `serial`'s shell in `folder`, `cols` × `rows`, until it
/// exits or is closed.
pub async fn run(address: &str, serial: &str, folder: &str, cols: u16, rows: u16, mut job: Job) -> Result<()> {
    let id = job.id;
    let mut commands = job.commands.take().ok_or_else(|| Failure::new(code::UNSUPPORTED, "The terminal needs a shell session"))?;
    let features = adb::host(address, &format!("host-serial:{serial}:features")).await.unwrap_or_default();
    let v2 = features.split(',').any(|f| f == "shell_v2");
    let command = command(folder);
    let service = if v2 { format!("shell,v2,TERM=xterm-256color,pty:{command}") } else { format!("shell:{command}") };
    let stream = adb::open(address, serial, &service).await.map_err(failed)?;
    let (mut reader, mut writer) = stream.into_split();
    if v2 {
        writer.write_all(&window(cols, rows)).await.map_err(failed)?;
    }
    let mut prompt = xcmd_core::shell::Prompt::new(MARKER);
    let mut packets = Packets::default();
    let mut buffer = vec![0; 16384];
    let result = loop {
        tokio::select! {
            _ = job.cancelled() => break Err(Failure::cancelled()),
            command = commands.recv() => match command {
                Some(Request::ShellInput { data, .. }) => {
                    let bytes = base64::engine::general_purpose::STANDARD.decode(data).map_err(|_| Failure::new("shell", "Invalid terminal input"))?;
                    let bytes = if v2 { packet(STDIN, &bytes) } else { bytes };
                    if let Err(e) = writer.write_all(&bytes).await {
                        break Err(failed(e));
                    }
                }
                Some(Request::ShellResize { cols, rows, .. }) => {
                    if v2 && cols > 0 && rows > 0 {
                        if let Err(e) = writer.write_all(&window(cols, rows)).await {
                            break Err(failed(e));
                        }
                    }
                }
                // The panel moved (at a ready prompt): cd, typed.
                Some(Request::ShellCd { path, .. }) => {
                    let rest = path.strip_prefix('/').and_then(|p| p.strip_prefix(serial)).filter(|r| r.is_empty() || r.starts_with('/'));
                    let Some(rest) = rest else { continue };
                    if rest.chars().any(char::is_control) {
                        continue;
                    }
                    let typed = format!("cd -- {}\r", adb::quote(if rest.is_empty() { "/" } else { rest }));
                    let bytes = if v2 { packet(STDIN, typed.as_bytes()) } else { typed.into_bytes() };
                    if let Err(e) = writer.write_all(&bytes).await {
                        break Err(failed(e));
                    }
                }
                Some(_) => {}
                // Closed: the device's shell goes with the connection.
                None => break Ok(()),
            },
            read = reader.read(&mut buffer) => match read {
                Ok(0) => break Ok(()),
                Ok(n) if v2 => {
                    let mut exited = false;
                    for (kind, data) in packets.feed(&buffer[..n]) {
                        match kind {
                            STDOUT | STDERR => output(id, serial, &data, &mut prompt),
                            EXIT => exited = true,
                            _ => {}
                        }
                    }
                    if exited {
                        break Ok(());
                    }
                }
                Ok(n) => output(id, serial, &buffer[..n], &mut prompt),
                Err(e) => break Err(failed(e)),
            },
        }
    };
    let _ = writer.shutdown().await;
    result?;
    send(Response::Done { id, path: None, parent: None, name: None });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_read_across_pieces() {
        let mut p = Packets::default();
        let mut stream = packet(STDOUT, b"hello");
        stream.extend(packet(EXIT, &[0]));
        assert!(p.feed(&stream[..3]).is_empty());
        assert!(p.feed(&stream[3..8]).is_empty(), "not a whole packet yet");
        let rest = p.feed(&stream[8..]);
        assert_eq!(rest, [(STDOUT, b"hello".to_vec()), (EXIT, vec![0])]);
        assert_eq!(window(80, 24), packet(WINDOW, b"24x80,0x0\0"));
    }

    #[test]
    fn the_shell_starts_in_the_folder_and_reports_it() {
        let c = command("/sdcard/it's");
        assert!(c.starts_with("cd '/sdcard/it'\\''s' 2>/dev/null || cd /sdcard"), "{c}");
        assert!(c.contains("SetUserVar=XCMD_SHELL=") && c.ends_with("ENV=\"$XCMD_RC\" exec sh -i"));
        assert!(c.contains("rm -f \"$XCMD_RC\""), "the startup file removes itself");
    }
}
