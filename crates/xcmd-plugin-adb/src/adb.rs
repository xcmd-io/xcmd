//! The adb server's protocol (the adb tool's own, on 127.0.0.1:5037):
//! host requests, a device's transport, its `sync:` service (LIST, STAT,
//! RECV, SEND and their v2 forms) and `shell:` commands.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TIMEOUT: Duration = Duration::from_secs(30);
/// SEND's largest DATA packet.
pub const MAX_DATA: usize = 64 * 1024;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

async fn timed<T>(future: impl std::future::Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(TIMEOUT, future).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "The device didn't answer"))?
}

/// Where the adb server listens: `ADB_SERVER_SOCKET` (`tcp:host:port`), else
/// 127.0.0.1:5037.
pub fn server_address() -> String {
    std::env::var("ADB_SERVER_SOCKET")
        .ok()
        .and_then(|s| s.strip_prefix("tcp:").map(str::to_owned))
        .map(|s| if s.contains(':') { s } else { format!("127.0.0.1:{s}") })
        .unwrap_or_else(|| "127.0.0.1:5037".into())
}

async fn send_request(stream: &mut TcpStream, request: &str) -> io::Result<()> {
    timed(stream.write_all(format!("{:04x}{request}", request.len()).as_bytes())).await?;
    let mut status = [0; 4];
    timed(stream.read_exact(&mut status)).await?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => Err(io::Error::other(read_text(stream).await.unwrap_or_else(|_| "adb refused the request".into()))),
        _ => Err(invalid("Not an adb server")),
    }
}

/// A length-prefixed (4 hex digits) answer.
async fn read_text(stream: &mut TcpStream) -> io::Result<String> {
    let mut length = [0; 4];
    timed(stream.read_exact(&mut length)).await?;
    let length = usize::from_str_radix(std::str::from_utf8(&length).map_err(|_| invalid("Bad adb answer"))?, 16).map_err(|_| invalid("Bad adb answer"))?;
    let mut text = vec![0; length];
    timed(stream.read_exact(&mut text)).await?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// A host request's answer (`host:devices-l`).
pub async fn host(address: &str, request: &str) -> io::Result<String> {
    let mut stream = timed(TcpStream::connect(address)).await?;
    send_request(&mut stream, request).await?;
    read_text(&mut stream).await
}

/// A stream to service `service` (`sync:`, `shell:…`) of device `serial`.
pub async fn open(address: &str, serial: &str, service: &str) -> io::Result<TcpStream> {
    let mut stream = timed(TcpStream::connect(address)).await?;
    send_request(&mut stream, &format!("host:transport:{serial}")).await?;
    send_request(&mut stream, service).await?;
    Ok(stream)
}

/// A device of `host:devices-l`: its serial, state and model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub state: String,
    pub model: String,
}

pub fn devices(text: &str) -> Vec<Device> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let serial = words.next()?.to_owned();
            let state = words.next()?.to_owned();
            let model = words.find_map(|w| w.strip_prefix("model:")).unwrap_or("").replace('_', " ");
            Some(Device { serial, state, model })
        })
        .collect()
}

/// Quotes `text` for the device's shell.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Runs `command` in the device's shell: its exit status and output.
pub async fn shell(address: &str, serial: &str, command: &str) -> io::Result<(i32, String)> {
    const MARK: &str = "\u{1}xcmd-exit:";
    let mut stream = open(address, serial, &format!("shell:{command} 2>&1; echo \"{MARK}$?\"")).await?;
    let mut output = Vec::new();
    timed(stream.read_to_end(&mut output)).await?;
    let text = String::from_utf8_lossy(&output).replace("\r\n", "\n");
    let (out, status) = text.rsplit_once(MARK).ok_or_else(|| invalid("The device's shell gave no exit status"))?;
    Ok((status.trim().parse().unwrap_or(-1), out.trim_end().to_owned()))
}

/// What `stat` says of a path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    pub mode: u32,
    pub size: u64,
    pub mtime: i64,
}

impl Stat {
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
    pub fn is_link(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }
}

/// A `sync:` session.
pub struct Sync {
    stream: TcpStream,
    /// The device has LIS2/STA2 (64-bit sizes; `stat` follows links).
    pub v2: bool,
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// A sync_stat_v2: id, error, dev, ino (u64), mode, nlink, uid, gid, size
/// (u64), atime, mtime, ctime (i64).
fn stat_v2(b: &[u8]) -> Stat {
    Stat { mode: u32_at(b, 24), size: u64::from_le_bytes(b[40..48].try_into().unwrap()), mtime: i64::from_le_bytes(b[56..64].try_into().unwrap()) }
}

impl Sync {
    pub async fn open(address: &str, serial: &str, v2: bool) -> io::Result<Sync> {
        Ok(Sync { stream: open(address, serial, "sync:").await?, v2 })
    }

    async fn request(&mut self, id: &[u8; 4], path: &str) -> io::Result<()> {
        let mut packet = id.to_vec();
        packet.extend((path.len() as u32).to_le_bytes());
        packet.extend(path.as_bytes());
        timed(self.stream.write_all(&packet)).await
    }

    async fn read(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; n];
        timed(self.stream.read_exact(&mut bytes)).await?;
        Ok(bytes)
    }

    async fn fail(&mut self, length: u32) -> io::Error {
        match self.read(length as usize).await {
            Ok(text) => io::Error::other(String::from_utf8_lossy(&text).into_owned()),
            Err(e) => e,
        }
    }

    /// `stat`, following a link with v2 (`lstat` when `link`); None if
    /// there's nothing.
    pub async fn stat(&mut self, path: &str, link: bool) -> io::Result<Option<Stat>> {
        if self.v2 {
            self.request(if link { b"LST2" } else { b"STA2" }, path).await?;
            let b = self.read(72).await?;
            if &b[..4] != b"STA2" && &b[..4] != b"LST2" {
                return Err(invalid("Bad sync answer"));
            }
            if u32_at(&b, 4) != 0 {
                return Ok(None);
            }
            return Ok(Some(stat_v2(&b)));
        }
        self.request(b"STAT", path).await?;
        let b = self.read(16).await?;
        if &b[..4] != b"STAT" {
            return Err(invalid("Bad sync answer"));
        }
        let stat = Stat { mode: u32_at(&b, 4), size: u64::from(u32_at(&b, 8)), mtime: i64::from(u32_at(&b, 12)) };
        Ok((stat.mode != 0).then_some(stat))
    }

    /// A folder's items (not `.` and `..`), with `lstat`'s values.
    pub async fn list(&mut self, path: &str) -> io::Result<Vec<(String, Stat)>> {
        let mut out = Vec::new();
        if self.v2 {
            self.request(b"LIS2", path).await?;
            loop {
                // sync_dent_v2: a sync_stat_v2, then the name's length.
                let b = self.read(76).await?;
                match &b[..4] {
                    b"DNT2" => {
                        let name = String::from_utf8_lossy(&self.read(u32_at(&b, 72) as usize).await?).into_owned();
                        if u32_at(&b, 4) == 0 && name != "." && name != ".." {
                            out.push((name, stat_v2(&b)));
                        }
                    }
                    b"DONE" => return Ok(out),
                    _ => return Err(invalid("Bad sync answer")),
                }
            }
        }
        self.request(b"LIST", path).await?;
        loop {
            let b = self.read(20).await?;
            match &b[..4] {
                b"DENT" => {
                    let name = String::from_utf8_lossy(&self.read(u32_at(&b, 16) as usize).await?).into_owned();
                    if name != "." && name != ".." {
                        out.push((name, Stat { mode: u32_at(&b, 4), size: u64::from(u32_at(&b, 8)), mtime: i64::from(u32_at(&b, 12)) }));
                    }
                }
                b"DONE" => return Ok(out),
                _ => return Err(invalid("Bad sync answer")),
            }
        }
    }

    /// Starts sending a file's bytes (RECV); read them with [`Sync::chunk`].
    pub async fn recv(&mut self, path: &str) -> io::Result<()> {
        self.request(b"RECV", path).await
    }

    /// The next DATA of a RECV; None at its DONE.
    pub async fn chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        let b = self.read(8).await?;
        let length = u32_at(&b, 4);
        match &b[..4] {
            b"DATA" => Ok(Some(self.read(length as usize).await?)),
            b"DONE" => Ok(None),
            b"FAIL" => Err(self.fail(length).await),
            _ => Err(invalid("Bad sync answer")),
        }
    }

    /// Sends a file (SEND) with `mode` and `mtime`: the bytes `next` gives
    /// (empty: the end).
    pub async fn send<F>(&mut self, path: &str, mode: u32, mtime: u32, mut next: F) -> io::Result<()>
    where
        F: FnMut(&mut [u8]) -> io::Result<usize>,
    {
        self.request(b"SEND", &format!("{path},{mode}")).await?;
        let mut buffer = vec![0; MAX_DATA];
        loop {
            let n = next(&mut buffer)?;
            if n == 0 {
                break;
            }
            let mut packet = b"DATA".to_vec();
            packet.extend((n as u32).to_le_bytes());
            packet.extend(&buffer[..n]);
            timed(self.stream.write_all(&packet)).await?;
        }
        let mut done = b"DONE".to_vec();
        done.extend(mtime.to_le_bytes());
        timed(self.stream.write_all(&done)).await?;
        let b = self.read(8).await?;
        match &b[..4] {
            b"OKAY" => Ok(()),
            b"FAIL" => Err(self.fail(u32_at(&b, 4)).await),
            _ => Err(invalid("Bad sync answer")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_and_quotes() {
        let list = "R58M12ABC device usb:1-1 product:beyond0 model:SM_G970F device:beyond0 transport_id:3\n192.168.1.5:5555 unauthorized transport_id:4\n";
        let found = devices(list);
        assert_eq!(found[0], Device { serial: "R58M12ABC".into(), state: "device".into(), model: "SM G970F".into() });
        assert_eq!((found[1].serial.as_str(), found[1].state.as_str(), found[1].model.as_str()), ("192.168.1.5:5555", "unauthorized", ""));
        assert_eq!(quote("it's"), r"'it'\''s'");
    }
}
