//! Private loopback transport for a pinned source owned by the plugin host.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::view::source::{ByteSource, PluginFile};

const BLOCK: u64 = 256 * 1024;
const MAX_ERROR: usize = 8192;

pub struct RangeServer {
    source: PluginFile,
    cancelled: Arc<AtomicBool>,
    config: String,
}

impl RangeServer {
    pub fn start(source: PluginFile, cancelled: Arc<AtomicBool>) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret)
            .map_err(|error| io::Error::other(format!("Cannot generate range token: {error}")))?;
        let token: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        let config = format!(
            "XCMD-RANGE-1 {} {} {token}",
            listener.local_addr()?.port(),
            source.len()
        );
        let mut worker_source = source.with_cancellation(cancelled.clone());
        let worker_cancelled = cancelled.clone();
        thread::Builder::new()
            .name("xcmd-zip-ranges".into())
            .spawn(move || {
                while !worker_cancelled.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if let Err(error) = stream.set_nonblocking(false) {
                                eprintln!("xcmd: ZIP range connection: {error}");
                                continue;
                            }
                            if let Err(error) = stream.set_nodelay(true) {
                                eprintln!("xcmd: ZIP range connection: {error}");
                                continue;
                            }
                            if let Err(error) =
                                stream.set_read_timeout(Some(Duration::from_secs(2)))
                            {
                                eprintln!("xcmd: ZIP range connection: {error}");
                                continue;
                            }
                            let mut received = [0u8; 64];
                            if stream.read_exact(&mut received).is_err()
                                || received
                                    .iter()
                                    .zip(token.bytes())
                                    .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                                    != 0
                            {
                                continue;
                            }
                            if let Err(error) = serve(&mut stream, &mut worker_source) {
                                if !worker_cancelled.load(Ordering::Acquire)
                                    && !matches!(
                                        error.kind(),
                                        io::ErrorKind::UnexpectedEof
                                            | io::ErrorKind::ConnectionReset
                                            | io::ErrorKind::BrokenPipe
                                    )
                                {
                                    eprintln!("xcmd: ZIP range transport: {error}");
                                }
                            }
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20))
                        }
                        Err(error) => {
                            eprintln!("xcmd: ZIP range listener: {error}");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            source,
            cancelled,
            config,
        })
    }

    pub fn config(&self) -> &str {
        &self.config
    }

    pub fn snapshot(&self, cancelled: Arc<AtomicBool>) -> io::Result<std::fs::File> {
        let mut source = self.source.with_cancellation(cancelled.clone());
        Ok(crate::mount::snapshot(&mut source, &cancelled)?.into_file())
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn serve(stream: &mut TcpStream, source: &mut PluginFile) -> io::Result<()> {
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(Duration::from_secs(45)))?;
    loop {
        let mut request = [0u8; 12];
        stream.read_exact(&mut request)?;
        let offset = u64::from_le_bytes(request[..8].try_into().expect("fixed request"));
        let length = u32::from_le_bytes(request[8..].try_into().expect("fixed request")) as u64;
        if length == 0
            || length > BLOCK
            || offset
                .checked_add(length)
                .is_none_or(|end| end > source.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid ZIP range request",
            ));
        }

        let mut data = vec![0u8; length as usize];
        let result = source
            .read_at_with_progress(offset, &mut data, &mut || {
                // Forward liveness while a nested ZIP is preparing its entry.
                stream.write_all(&[2, 0, 0, 0, 0])
            })
            .and_then(|count| {
                if count == data.len() {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Incomplete ZIP source read",
                    ))
                }
            });
        match result {
            Ok(()) => {
                stream.write_all(&[0])?;
                stream.write_all(&(data.len() as u32).to_le_bytes())?;
                stream.write_all(&data)?;
            }
            Err(error) => {
                let message = error.to_string();
                let message = &message.as_bytes()[..message.len().min(MAX_ERROR)];
                stream.write_all(&[1])?;
                stream.write_all(&(message.len() as u32).to_le_bytes())?;
                stream.write_all(message)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::PluginHost;
    use std::io::BufRead;
    use std::process::Command;
    use xcmd_protocol::{op, NameRules, PluginInfo, Request, Response, PROTOCOL_VERSION};

    #[test]
    fn progress_source_fixture() {
        if std::env::var_os("XCMD_TEST_PROGRESS_SOURCE").is_none() {
            return;
        }
        println!();
        let emit = |response: Response| {
            println!("{}", response.to_line());
            io::stdout().flush().unwrap();
        };
        for line in io::stdin().lock().lines() {
            let request = Request::from_line(&line.unwrap()).unwrap();
            match request {
                Request::Hello { id, .. } => emit(Response::Hello {
                    id,
                    info: Box::new(PluginInfo {
                        props: Vec::new(),
                        layouts: Vec::new(),
                        root_item_icon: None,
                        root_columns: Vec::new(),
                        name: "Progress fixture".into(),
                        version: None,
                        protocol: PROTOCOL_VERSION,
                        sep: "/".into(),
                        home: "/".into(),
                        root_name: None,
                        root_icon: None,
                        columns: vec![],
                        ops: vec![op::READ.into()],
                        names: NameRules::basic("/"),
                        local: false,
                        container: None,
                        package: None,
                        contribution: None,
                        roles: Vec::new(),
                        actions: Vec::new(),
                    }),
                }),
                Request::Read { id, length, .. } => {
                    if length != 0 {
                        let mode = std::env::var("XCMD_TEST_PROGRESS_MODE").unwrap_or_default();
                        let count = match mode.as_str() {
                            "progress" => 10,
                            "silent" => 0,
                            _ => 1,
                        };
                        for _ in 0..count {
                            emit(Response::Progress {
                                id,
                                done: 0,
                                total: None,
                                bytes: 2,
                                total_bytes: Some(4),
                                current: None,
                                skipped: 0,
                                waiting: None,
                            });
                            if mode == "progress" {
                                thread::sleep(Duration::from_millis(75));
                            }
                        }
                        if mode == "silent" {
                            thread::sleep(Duration::from_millis(750));
                        }
                    }
                    emit(Response::Data {
                        id,
                        size: 4,
                        revision: "revision".into(),
                        data: if length == 0 { "" } else { "ZGF0YQ==" }.into(),
                    });
                    emit(Response::Done {
                        id,
                        path: None,
                        parent: None,
                        name: None,
                    });
                }
                _ => {}
            }
        }
        std::process::exit(0);
    }

    #[test]
    fn forwards_source_progress() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "range::tests::progress_source_fixture",
            "--nocapture",
            "--",
        ]);
        command.env("XCMD_TEST_PROGRESS_SOURCE", "1");
        let host = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let cancelled = Arc::new(AtomicBool::new(false));
        let source = PluginFile::open(host, "/file".into(), cancelled.clone()).unwrap();
        let server = RangeServer::start(source, cancelled).unwrap();
        let parts: Vec<_> = server.config().split_whitespace().collect();
        let port: u16 = parts[1].parse().unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(parts[3].as_bytes()).unwrap();
        stream.write_all(&0u64.to_le_bytes()).unwrap();
        stream.write_all(&4u32.to_le_bytes()).unwrap();
        let mut frame = [0; 5];
        stream.read_exact(&mut frame).unwrap();
        assert_eq!(frame, [2, 0, 0, 0, 0]);
        stream.read_exact(&mut frame).unwrap();
        assert_eq!(frame, [0, 4, 0, 0, 0]);
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"data");
    }
}
