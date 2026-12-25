//! SSH servers: connecting, checking the server's key, and logging in as
//! `ssh` does (`auth`, `agent`). What is done over the connection is
//! the plugin's.

mod agent;
mod auth;
#[cfg(any(test, feature = "ssh-testing"))]
pub mod testing;
pub mod tunnel;

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::client;
use tokio::sync::{mpsc, oneshot};
use xcmd_protocol::{code, Choice};

use crate::credentials::Secret;
use crate::{Failure, Job, Result};
use tunnel::{Hop, Stream};

pub use agent::path as agent_path;
pub use auth::forget_unlocked_keys;

/// How long connecting, and each step after it, may take.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Where to connect, as whom, and with what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    /// What it is connected to for, in forms and messages (`SFTP`).
    pub service: &'static str,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// The fingerprint of its key (`SHA256:…`), once the user trusted it.
    pub host_key: Option<String>,
    /// The one private key to log in with (`~` = home, relative = in
    /// `~/.ssh`). None: the agent's keys and the usual ones in `~/.ssh`.
    pub identity_file: Option<String>,
    /// Whether the SSH agent may be asked.
    pub agent: bool,
    /// The SSH server to go through to it, by name (see [`Hop`]). None:
    /// straight to it.
    pub through: Option<String>,
}

impl Server {
    /// What its password is saved for (see [`account_through`]).
    pub fn account(&self) -> String {
        account_through(&self.username, &self.host, self.port, self.through.as_deref())
    }

    /// Its saved password.
    pub fn secret(&self) -> Secret {
        password(&self.account())
    }
}

/// `user@host:port`.
pub fn account(username: &str, host: &str, port: u16) -> String {
    format!("{username}@{}:{port}", host.to_lowercase())
}

/// The [`account`], and the SSH server gone through to it: behind another,
/// `localhost` (say) is another server.
pub fn account_through(username: &str, host: &str, port: u16, through: Option<&str>) -> String {
    via(account(username, host, port), through)
}

/// `account` on a server, or the server, and the SSH server gone through to
/// it, if any.
pub fn via(account: String, through: Option<&str>) -> String {
    match through {
        None => account,
        Some(name) => format!("{account} via {}", Hop::parse(name).map_or_else(|_| name.to_owned(), |hop| hop.name())),
    }
}

/// The saved password of `account` (see [`account`]). Named after the SFTP
/// plugin, which had it first.
pub fn password(account: &str) -> Secret {
    Secret::new("xcmd.sftp", account)
}

/// A connection the user is logged in on.
pub struct Client {
    pub handle: client::Handle<ServerKey>,
    /// The fingerprint of the server's key.
    pub host_key: String,
    /// The server says it is OpenSSH.
    pub openssh: Arc<AtomicBool>,
    /// The connection it goes through, which lasts as long.
    _through: Option<Arc<Client>>,
}

/// `future`, for at most [`TIMEOUT`].
pub async fn network<T>(future: impl Future<Output = std::result::Result<T, russh::Error>>) -> Result<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(|_| Failure::new("connection", "SSH operation timed out"))?
        .map_err(|error| Failure::new("connection", error.to_string()))
}

/// Checks the server's key: hands its fingerprint to [`connect`], which
/// answers whether to go on.
pub struct ServerKey {
    keys: mpsc::UnboundedSender<(String, oneshot::Sender<bool>)>,
    accepted: Option<String>,
    /// Set once the server says it is OpenSSH.
    openssh: Arc<AtomicBool>,
}

impl client::Handler for ServerKey {
    type Error = russh::Error;

    async fn kex_done(&mut self, _: Option<&[u8]>, _: &russh::Names, session: &mut client::Session) -> std::result::Result<(), Self::Error> {
        let id = String::from_utf8_lossy(session.remote_sshid()).into_owned();
        self.openssh.store(id.contains("OpenSSH"), Ordering::Relaxed);
        Ok(())
    }

    async fn check_server_key(&mut self, key: &russh::keys::PublicKeyOrCertificate) -> std::result::Result<bool, Self::Error> {
        let fingerprint = key.public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
        // Re-keying must not replace the key approved at initial connection.
        if let Some(accepted) = &self.accepted {
            return Ok(accepted == &fingerprint);
        }
        let (reply, receiver) = oneshot::channel();
        if self.keys.send((fingerprint.clone(), reply)).is_err() {
            return Ok(false);
        }
        let accepted = receiver.await.unwrap_or(false);
        if accepted {
            self.accepted = Some(fingerprint);
        }
        Ok(accepted)
    }
}

/// Connects to `server` and logs in. A server without a `host_key` is asked
/// about, unless the user trusted that key for the same server elsewhere
/// (as an SFTP connection, or for tunnels); `trust` saves the fingerprint the user trusted. Nothing secret is
/// sent before the key is known to be right.
pub async fn connect(server: &Server, job: &mut Job, mut trust: impl FnMut(&str) -> Result<()> + Send) -> Result<Client> {
    job.check()?;
    let (stream, through): (Box<dyn Stream>, _) = match &server.through {
        Some(name) => {
            let through = tunnel::tunnel(name, job).await?;
            (through.open(&server.host, server.port).await?, Some(through))
        }
        None => {
            let stream = tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect((server.host.as_str(), server.port)))
                .await
                .map_err(|_| Failure::new("connection", format!("{} connection timed out", server.service)))??;
            (Box::new(stream), None)
        }
    };
    let (keys, mut receiver) = mpsc::unbounded_channel();
    let config = client::Config { keepalive_interval: Some(Duration::from_secs(30)), keepalive_max: 3, ..Default::default() };
    let openssh = Arc::new(AtomicBool::new(false));
    let handshake = client::connect_stream(Arc::new(config), stream, ServerKey { keys, accepted: None, openssh: openssh.clone() });
    tokio::pin!(handshake);
    let mut host_key = String::new();
    let mut deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut handle = loop {
        tokio::select! {
            result = &mut handshake => break result.map_err(|error| Failure::new("connection", error.to_string()))?,
            Some((fingerprint, reply)) = receiver.recv() => {
                match &server.host_key {
                    Some(expected) if *expected != fingerprint => {
                        let _ = reply.send(false);
                        return Err(Failure::new("host_key_changed", format!(
                            "SSH host key changed for {}. Expected {expected}, received {fingerprint}. No credentials were sent. Verify the change independently before updating the saved host key.",
                            server.account(),
                        )));
                    }
                    Some(_) => {}
                    None => {
                        // (Behind an SSH server, the same address is another.)
                        let known = if server.through.is_none() { tunnel::known_keys(&server.host, server.port)? } else { Vec::new() };
                        let warning = match known.first() {
                            Some(other) if !known.contains(&fingerprint) => format!("\nAnother connection trusts this server with a different key: {other}. The server may have changed, or this isn't it."),
                            _ => String::new(),
                        };
                        let trusted = known.contains(&fingerprint);
                        let answer = if trusted { None } else { Some(job.form(
                            &format!("Verify {} server", server.service),
                            format!("{}\nSSH host key: {fingerprint}\nVerify this fingerprint with the server administrator before trusting it.{warning}", server.account()),
                            Vec::new(),
                            vec![Choice::new("trust", "Trust and connect")],
                        ).await?) };
                        if answer.is_some_and(|answer| answer.choice != "trust") {
                            return Err(Failure::new(code::CANCELLED, "Cancelled"));
                        }
                        trust(&fingerprint)?;
                    }
                }
                host_key = fingerprint;
                let _ = reply.send(true);
                deadline = tokio::time::Instant::now() + TIMEOUT;
            }
            _ = job.cancelled() => return Err(Failure::cancelled()),
            _ = tokio::time::sleep_until(deadline) => return Err(Failure::new("connection", "SSH handshake timed out")),
        }
    };
    auth::authenticate(&mut handle, server, job).await?;
    job.check()?;
    Ok(Client { handle, host_key, openssh, _through: through })
}
