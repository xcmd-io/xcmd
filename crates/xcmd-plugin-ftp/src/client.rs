//! An FTP control connection (RFC 959, with RFC 2228/4217 TLS, RFC 2428
//! EPSV and RFC 3659 MLST/MLSD/SIZE/MDTM/REST) and its data connections.

use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use xcmd_plugin_kit::server::ConnectError;
use xcmd_plugin_kit::ssh::{tunnel, Client};
use xcmd_plugin_kit::tls::{self, Verifier};
use xcmd_plugin_kit::Failure;
use xcmd_protocol::code;

use crate::backend::{Config, Encryption};

/// How long to wait for a connection or a reply.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A connection to the server: straight, or through an SSH server.
type Net = Box<dyn tunnel::Stream>;

/// A plain or TLS connection.
pub enum Stream {
    Plain(Net),
    Tls(Box<tokio_rustls::client::TlsStream<Net>>),
    /// While a connection is upgraded to TLS.
    Closed,
}

fn closed<T>() -> Poll<io::Result<T>> {
    Poll::Ready(Err(io::Error::new(io::ErrorKind::NotConnected, "The connection is closed")))
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Stream::Closed => closed(),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Stream::Closed => closed(),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Stream::Closed => closed(),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Stream::Closed => closed(),
        }
    }
}

/// What the server said it can do (`FEAT`).
#[derive(Clone, Debug, Default)]
pub struct Features {
    pub mlst: bool,
    pub mfmt: bool,
    pub utf8: bool,
}

struct Tls {
    connector: TlsConnector,
    verifier: Arc<Verifier>,
    name: ServerName<'static>,
}

/// A reply: its code and text (the lines of a multi-line one joined).
#[derive(Debug)]
pub struct Reply {
    pub code: u16,
    pub text: String,
}

impl Reply {
    fn ok(&self) -> bool {
        self.code < 400
    }

    /// A failure for this (negative) reply to `what`.
    pub fn failure(&self, what: &str) -> Failure {
        let lower = self.text.to_ascii_lowercase();
        let code = match self.code {
            550 if ["no such", "not found", "doesn't exist", "does not exist", "cannot find", "can't find"].iter().any(|w| lower.contains(w)) => code::NOT_FOUND,
            550 | 530 | 532 => code::ACCESS_DENIED,
            553 => code::INVALID_NAME,
            500..=504 => code::UNSUPPORTED,
            _ => "ftp",
        };
        Failure::new(code, format!("{what}: {} {}", self.code, self.text.trim()))
    }
}

pub struct Control {
    stream: BufReader<Stream>,
    tls: Option<Tls>,
    /// Data connections are encrypted (`PROT P`).
    private: bool,
    peer: Peer,
    pub features: Features,
    pub used: Instant,
    /// EPSV failed once: PASV from then on.
    no_epsv: bool,
    /// Passive data connections failed to connect: active (EPRT/PORT).
    pub active: bool,
    /// Names are Latin-1 (a server without UTF8 that sent such bytes).
    pub latin1: bool,
}

/// Where data connections go.
enum Peer {
    /// The server's address, and this computer's as it sees it (for active
    /// mode).
    Direct { server: IpAddr, local: IpAddr },
    /// The server as the SSH server knows it. (Active mode isn't possible:
    /// the server can't connect to this computer.)
    Through { client: Arc<Client>, host: String },
}

/// A data connection: made (passive), or waited for (active).
enum Data {
    Connected(Net),
    Listening(tokio::net::TcpListener),
}

/// Bytes as text: UTF-8, or Latin-1 (each byte its own character).
pub fn decode(bytes: &[u8], latin1: bool) -> String {
    if latin1 { bytes.iter().map(|&b| b as char).collect() } else { String::from_utf8_lossy(bytes).into_owned() }
}

/// Text as the server's bytes: Latin-1 where it can be, else UTF-8.
pub fn encode(text: &str, latin1: bool) -> Vec<u8> {
    if latin1 && text.chars().all(|c| (c as u32) < 256) { text.chars().map(|c| c as u8).collect() } else { text.as_bytes().to_vec() }
}

fn io_failure(what: &str, error: io::Error) -> Failure {
    Failure::new("io", format!("{what}: {error}"))
}

async fn timed<T>(what: &str, future: impl std::future::Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(TIMEOUT, future).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{what} timed out")))?
}

fn tls_for(config: &Config) -> Result<Tls, Failure> {
    let (client, verifier) = tls::client(config.certificate.as_deref()).map_err(|e| Failure::new("tls", e.to_string()))?;
    let name = ServerName::try_from(config.host.clone()).map_err(|_| Failure::new(code::INVALID_PATH, format!("“{}” is not a host name", config.host)))?;
    Ok(Tls { connector: TlsConnector::from(client), verifier, name })
}

impl Control {
    /// Connects and logs in.
    pub async fn connect(config: &Config, password: Option<&str>, through: Option<&Arc<Client>>) -> Result<Control, ConnectError> {
        let (net, peer): (Net, Peer) = match through {
            Some(client) => (client.open(&config.host, config.port).await?, Peer::Through { client: client.clone(), host: config.host.clone() }),
            None => {
                let address = format!("{}:{}", config.host, config.port);
                let tcp = timed("Connecting", TcpStream::connect(&address)).await.map_err(|e| io_failure(&format!("Cannot connect to {address}"), e))?;
                tcp.set_nodelay(true).ok();
                let peer = Peer::Direct { server: tcp.peer_addr()?.ip(), local: tcp.local_addr()?.ip() };
                (Box::new(tcp), peer)
            }
        };
        let tls = if config.encryption == Encryption::None { None } else { Some(tls_for(config)?) };
        let stream = match (&tls, config.encryption) {
            (Some(tls), Encryption::Implicit) => Stream::Tls(Box::new(handshake(tls, net).await?)),
            _ => Stream::Plain(net),
        };
        let mut control = Control { stream: BufReader::new(stream), tls, private: false, peer, features: Features::default(), used: Instant::now(), no_epsv: false, active: false, latin1: false };
        let greeting = control.reply().await?;
        if greeting.code != 220 {
            return Err(greeting.failure("The server refused the connection").into());
        }
        if config.encryption == Encryption::Explicit {
            let reply = control.command("AUTH TLS").await?;
            if reply.code != 234 {
                return Err(ConnectError::Unencrypted);
            }
            let Stream::Plain(net) = std::mem::replace(&mut control.stream, BufReader::new(Stream::Closed)).into_inner() else { unreachable!() };
            let tls = control.tls.as_ref().unwrap();
            control.stream = BufReader::new(Stream::Tls(Box::new(handshake(tls, net).await?)));
        }
        if control.tls.is_some() {
            control.command("PBSZ 0").await?;
            let reply = control.command("PROT P").await?;
            control.private = reply.code == 200;
        }
        let user = if config.username.is_empty() { "anonymous" } else { &config.username };
        let reply = control.command(&format!("USER {user}")).await?;
        let reply = match reply.code {
            230 => reply,
            331 | 332 => {
                let password = match (password, config.username.is_empty()) {
                    (Some(p), _) => p,
                    (None, true) => "anonymous@",
                    (None, false) => return Err(ConnectError::Password(None)),
                };
                control.command(&format!("PASS {password}")).await?
            }
            _ => return Err(ConnectError::Password(Some(reply.text))),
        };
        match reply.code {
            230 | 202 => {}
            530 if config.username.is_empty() => return Err(ConnectError::Failed(reply.failure("The server allows no anonymous login"))),
            530 => return Err(ConnectError::Password(Some(reply.text.trim().to_owned()))),
            _ => return Err(ConnectError::Failed(reply.failure("Login failed"))),
        }
        let features = control.command("FEAT").await?;
        if features.code == 211 {
            for line in features.text.lines().map(|l| l.trim().to_ascii_uppercase()) {
                let word = line.split_whitespace().next().unwrap_or_default();
                match word {
                    "MLST" => control.features.mlst = true,
                    "MFMT" => control.features.mfmt = true,
                    "UTF8" => control.features.utf8 = true,
                    _ => {}
                }
            }
        }
        if control.features.utf8 {
            control.command("OPTS UTF8 ON").await?;
        }
        control.expect("TYPE I", "Binary mode").await?;
        Ok(control)
    }

    /// Reads one reply.
    async fn line(&mut self) -> io::Result<String> {
        let mut bytes = Vec::new();
        timed("Waiting for the server", self.stream.read_until(b'\n', &mut bytes)).await?;
        Ok(decode(&bytes, self.latin1 || std::str::from_utf8(&bytes).is_err() && !self.features.utf8))
    }

    pub async fn reply(&mut self) -> io::Result<Reply> {
        let mut text = String::new();
        let first = self.line().await?;
        if first.is_empty() {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "The server closed the connection"));
        }
        let code: u16 = first.get(..3).and_then(|c| c.parse().ok()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("Not an FTP reply: {}", first.trim_end())))?;
        text.push_str(first.get(4..).unwrap_or_default().trim_end_matches(['\r', '\n']));
        if first.as_bytes().get(3) == Some(&b'-') {
            let end = format!("{code} ");
            loop {
                let line = self.line().await?;
                if line.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "The server closed the connection"));
                }
                if line.starts_with(&end) {
                    text.push('\n');
                    text.push_str(line[4..].trim_end_matches(['\r', '\n']));
                    break;
                }
                text.push('\n');
                text.push_str(line.trim_end_matches(['\r', '\n']));
            }
        }
        self.used = Instant::now();
        Ok(Reply { code, text })
    }

    /// Sends a command and reads its reply.
    pub async fn command(&mut self, command: &str) -> io::Result<Reply> {
        if command.contains(['\r', '\n']) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "A name cannot contain line breaks"));
        }
        let mut bytes = encode(command, self.latin1);
        bytes.extend(b"\r\n");
        let stream = self.stream.get_mut();
        timed("Sending to the server", async {
            stream.write_all(&bytes).await?;
            stream.flush().await
        })
        .await?;
        self.reply().await
    }

    /// A command that must succeed.
    pub async fn expect(&mut self, command: &str, what: &str) -> Result<Reply, Failure> {
        let reply = self.command(command).await.map_err(|e| io_failure(what, e))?;
        if reply.ok() { Ok(reply) } else { Err(reply.failure(what)) }
    }

    /// Opens a data connection and sends `command` on it (`RETR x`,
    /// `MLSD`…); the stream, once the server accepted it.
    pub async fn transfer(&mut self, command: &str, what: &str) -> Result<Stream, Failure> {
        let data = self.data(what).await?;
        let reply = self.command(command).await.map_err(|e| io_failure(what, e))?;
        if reply.code != 125 && reply.code != 150 {
            return Err(reply.failure(what));
        }
        let net: Net = match data {
            Data::Connected(net) => net,
            Data::Listening(listener) => {
                let (tcp, _) = timed("Waiting for the server's data connection", listener.accept()).await.map_err(|e| io_failure(what, e))?;
                tcp.set_nodelay(true).ok();
                Box::new(tcp)
            }
        };
        Ok(match (&self.tls, self.private) {
            (Some(tls), true) => Stream::Tls(Box::new(handshake(tls, net).await.map_err(|e| match e {
                ConnectError::Failed(f) => f,
                _ => Failure::new("tls", format!("{what}: the data connection's certificate didn't verify")),
            })?)),
            _ => Stream::Plain(net),
        })
    }

    /// The end of a transfer: its reply (226).
    pub async fn finish(&mut self, what: &str) -> Result<(), Failure> {
        let reply = self.reply().await.map_err(|e| io_failure(what, e))?;
        if reply.ok() { Ok(()) } else { Err(reply.failure(what)) }
    }

    /// A data connection: passive, or active where passive ones can't
    /// reach the server (a firewall in front of it).
    async fn data(&mut self, what: &str) -> Result<Data, Failure> {
        if !self.active {
            match self.passive(what).await {
                Ok(net) => return Ok(Data::Connected(net)),
                Err(error) if error.code == "unreachable" && matches!(self.peer, Peer::Direct { .. }) => self.active = true,
                Err(error) => return Err(error),
            }
        }
        let Peer::Direct { local, .. } = self.peer else { return Err(Failure::new(code::UNSUPPORTED, format!("{what}: active mode isn't possible through an SSH tunnel"))) };
        let listener = tokio::net::TcpListener::bind((local, 0)).await.map_err(|e| io_failure(what, e))?;
        let port = listener.local_addr().map_err(|e| io_failure(what, e))?.port();
        let family = if local.is_ipv6() { 2 } else { 1 };
        let reply = self.command(&format!("EPRT |{family}|{}|{port}|", local)).await.map_err(|e| io_failure(what, e))?;
        if !reply.ok() {
            let IpAddr::V4(v4) = local else { return Err(reply.failure(what)) };
            let [a, b, c, d] = v4.octets();
            let reply = self.command(&format!("PORT {a},{b},{c},{d},{},{}", port >> 8, port & 0xff)).await.map_err(|e| io_failure(what, e))?;
            if !reply.ok() {
                return Err(reply.failure(what));
            }
        }
        Ok(Data::Listening(listener))
    }

    async fn passive(&mut self, what: &str) -> Result<Net, Failure> {
        let mut port = None;
        if !self.no_epsv {
            let reply = self.command("EPSV").await.map_err(|e| io_failure(what, e))?;
            if reply.code == 229 {
                port = reply.text.split('|').nth(3).and_then(|p| p.parse::<u16>().ok());
            } else {
                self.no_epsv = true;
            }
        }
        let port = match port {
            Some(port) => port,
            None => {
                let reply = self.command("PASV").await.map_err(|e| io_failure(what, e))?;
                if reply.code != 227 {
                    return Err(reply.failure(what));
                }
                let numbers: Vec<u16> = reply
                    .text
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| s.parse().ok())
                    .collect();
                let p = numbers.len().checked_sub(2).ok_or_else(|| Failure::new("ftp", format!("{what}: unreadable PASV reply")))?;
                // The address it names is often a private one behind NAT:
                // the control connection's is used.
                numbers[p].checked_mul(256).and_then(|high| high.checked_add(numbers[p + 1])).ok_or_else(|| Failure::new("ftp", format!("{what}: unreadable PASV reply")))?
            }
        };
        let server = match &self.peer {
            Peer::Direct { server, .. } => *server,
            Peer::Through { client, host } => return client.open(host, port).await,
        };
        // Not reachable: the server's reply stays unanswered (it times out
        // or is closed by the next command), and active mode is tried.
        let tcp = timed("Opening a data connection", TcpStream::connect((server, port))).await.map_err(|e| Failure::new("unreachable", format!("{what}: {e}")))?;
        tcp.set_nodelay(true).ok();
        Ok(Box::new(tcp))
    }

    /// Lists folder `path`: its lines, by MLSD or LIST.
    pub async fn list(&mut self, path: &str) -> Result<String, Failure> {
        let cwd = self.command(&format!("CWD {path}")).await.map_err(|e| io_failure("Opening the folder", e))?;
        if !cwd.ok() {
            return Err(cwd.failure(&format!("Opening {path}")));
        }
        let command = if self.features.mlst { "MLSD" } else { "LIST -a" };
        let mut data = match self.transfer(command, "Listing the folder").await {
            Err(error) if command == "LIST -a" && error.code == code::UNSUPPORTED => self.transfer("LIST", "Listing the folder").await?,
            other => other?,
        };
        let mut bytes = Vec::new();
        timed("Listing", (&mut data).take(64 * 1024 * 1024).read_to_end(&mut bytes)).await.map_err(|e| io_failure("Listing the folder", e))?;
        drop(data);
        self.finish("Listing the folder").await?;
        // Names in Latin-1 (or another 8-bit set): from now on, each byte
        // is a character, and is sent back as that byte.
        if !self.latin1 && !self.features.utf8 && std::str::from_utf8(&bytes).is_err() {
            self.latin1 = true;
        }
        Ok(decode(&bytes, self.latin1))
    }
}

async fn handshake(tls: &Tls, net: Net) -> Result<tokio_rustls::client::TlsStream<Net>, ConnectError> {
    match timed("TLS handshake", tls.connector.connect(tls.name.clone(), net)).await {
        Ok(stream) => Ok(stream),
        Err(error) => Err(match tls.verifier.refused() {
            Some(refused) => ConnectError::Certificate(refused),
            None => ConnectError::Failed(io_failure("TLS handshake failed", error)),
        }),
    }
}
