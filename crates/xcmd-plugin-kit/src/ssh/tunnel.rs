//! Reaching a server through another, an SSH server that forwards to it
//! (as `ssh -J` does): the SSH servers used for that, shared by all plugins
//! (`[ssh."user@host"]` in the settings file), the section of a connection's
//! form where one is entered, and the forwarding itself.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};

use russh::ChannelOpenFailure;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex as AsyncMutex;
use xcmd_protocol::props::{PropChange, PropDecl, PropType};
use xcmd_protocol::{code, Choice, FormField, FormSection, Kind, Suggestion};

use super::{account, connect, Client, Server, TIMEOUT};
use crate::{Failure, Job, Result};

/// The table of the SSH servers.
const TABLE: &str = "ssh";

/// A connection to a server, straight or through another.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// An SSH server to go through: which one, as whom. Written `user@host`,
/// with `:port` unless it is 22, and the host in lower case; that is its
/// name in the settings, and in the connections that use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    pub username: String,
    pub host: String,
    pub port: u16,
}

impl Hop {
    pub fn new(username: &str, host: &str, port: u16) -> Result<Self> {
        let (username, host) = (username.trim(), host.trim());
        let odd = |c: char| c.is_whitespace() || c.is_control() || "@/[]".contains(c);
        if host.is_empty() || host.contains(odd) || port == 0 || username.is_empty() || username.chars().any(char::is_control) {
            return Err(Failure::new(code::INVALID_VALUE, "The SSH tunnel needs a hostname, a port from 1 to 65535, and a username"));
        }
        Ok(Self { username: username.to_owned(), host: host.to_lowercase(), port })
    }

    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Failure::new(code::INVALID_VALUE, "Enter the SSH server of the tunnel as user@host or user@host:port");
        let (username, address) = text.trim().rsplit_once('@').ok_or_else(invalid)?;
        let (host, port) = match address.strip_prefix('[') {
            Some(rest) => {
                let (host, after) = rest.split_once(']').ok_or_else(invalid)?;
                let port = if after.is_empty() { None } else { Some(after.strip_prefix(':').ok_or_else(invalid)?) };
                (host, port)
            }
            // (More than one colon: an IPv6 address.)
            None if address.matches(':').count() == 1 => address.split_once(':').map_or((address, None), |(h, p)| (h, Some(p))),
            None => (address, None),
        };
        let port = port.map_or(Ok(22), |p| p.parse().map_err(|_| invalid()))?;
        Self::new(username, host, port).map_err(|_| invalid())
    }

    pub fn name(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        match self.port {
            22 => format!("{}@{host}", self.username),
            port => format!("{}@{host}:{port}", self.username),
        }
    }

    /// What its password is saved for: the same as for an SFTP connection
    /// to it.
    pub fn account(&self) -> String {
        account(&self.username, &self.host, self.port)
    }

    /// The server, with what is saved about it.
    fn server(&self) -> Result<Server> {
        let entry = entry(&xcmd_core::config::load()?, self).unwrap_or_default();
        Ok(Server {
            service: "SSH tunnel",
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            host_key: entry.host_key,
            identity_file: entry.identity_file,
            agent: entry.agent != Some(false),
            through: None,
        })
    }
}

/// What is saved about a [`Hop`]. Members of a later version are let be.
#[derive(Clone, Debug, Default, Deserialize)]
struct Entry {
    host_key: Option<String>,
    identity_file: Option<String>,
    agent: Option<bool>,
}

/// A saved SFTP connection, as far as it matters here.
#[derive(Deserialize)]
struct Sftp {
    host: String,
    port: u16,
    username: String,
    ssh: Option<String>,
    #[serde(flatten)]
    entry: Entry,
}

/// The saved SSH servers.
fn hops(config: &toml::Table) -> Vec<(Hop, Entry)> {
    let Some(table) = config.get(TABLE).and_then(toml::Value::as_table) else { return Vec::new() };
    table.iter().filter_map(|(name, v)| Some((Hop::parse(name).ok()?, v.clone().try_into().ok()?))).collect()
}

fn entry(config: &toml::Table, hop: &Hop) -> Option<Entry> {
    hops(config).into_iter().find(|(h, _)| h == hop).map(|(_, e)| e)
}

/// The SFTP connections that go straight to their server, by name.
fn sftp(config: &toml::Table) -> Vec<(String, Hop, Entry)> {
    let connections = config.get("plugin").and_then(|p| p.get("sftp")).and_then(|s| s.get("connections")).and_then(toml::Value::as_table);
    connections
        .into_iter()
        .flatten()
        .filter_map(|(name, v)| {
            let c: Sftp = v.clone().try_into().ok()?;
            let hop = Hop::new(&c.username, &c.host, c.port).ok()?;
            c.ssh.is_none().then_some((name.clone(), hop, c.entry))
        })
        .collect()
}

/// How many saved connections, of all plugins, go through `hop`.
fn users(config: &toml::Table, hop: &Hop) -> usize {
    let plugins = config.get("plugin").and_then(toml::Value::as_table);
    plugins
        .into_iter()
        .flat_map(|p| p.values())
        .filter_map(|p| p.get("connections").and_then(toml::Value::as_table))
        .flat_map(|c| c.values())
        .filter_map(|c| c.get(TABLE).and_then(toml::Value::as_str))
        .filter(|name| Hop::parse(name).as_ref().ok() == Some(hop))
        .count()
}

/// The keys the user trusted `host` with, for a connection straight to it.
pub(super) fn known_keys(host: &str, port: u16) -> Result<Vec<String>> {
    let config = xcmd_core::config::load()?;
    let all = hops(&config).into_iter().chain(sftp(&config).into_iter().map(|(_, hop, entry)| (hop, entry)));
    Ok(all.filter(|(hop, _)| hop.host == host.to_lowercase() && hop.port == port).filter_map(|(_, entry)| entry.host_key).collect())
}

/// Whether `account` is an SSH server's that connections go through: then
/// its password is still needed.
pub fn is_hop(account: &str) -> Result<bool> {
    Ok(hops(&xcmd_core::config::load()?).iter().any(|(hop, _)| hop.account() == account))
}

/// Changes what is saved about `hop` (made if it isn't there).
fn update(hop: &Hop, change: impl FnOnce(&mut toml::Table)) -> Result<()> {
    xcmd_core::config::update(|config| {
        let broken = || std::io::Error::other("Invalid SSH server configuration");
        let table = config
            .entry(TABLE)
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(broken)?;
        // (By hand, it may be written another way.)
        let name = table.keys().find(|name| Hop::parse(name).as_ref().ok() == Some(hop)).cloned().unwrap_or_else(|| hop.name());
        let entry = table.entry(name).or_insert_with(|| toml::Value::Table(toml::Table::new()));
        change(entry.as_table_mut().ok_or_else(broken)?);
        Ok(())
    })
    .map_err(|error| Failure::new("configuration", error.to_string()))
}

/// Saves `hop` if it isn't yet, with the key settings of an SFTP connection
/// to the same account, if there is one.
pub fn adopt(hop: &Hop) -> Result<()> {
    let config = xcmd_core::config::load()?;
    if entry(&config, hop).is_some() {
        return Ok(());
    }
    let like = sftp(&config).into_iter().find(|(_, h, _)| h == hop).map(|(_, _, e)| e).unwrap_or_default();
    update(hop, |entry| {
        if let Some(file) = like.identity_file {
            entry.insert("identity_file".into(), file.into());
        }
        if let Some(agent) = like.agent {
            entry.insert("agent".into(), agent.into());
        }
    })
}

/// After a connection through `name` was removed: forgets the SSH server if
/// no other goes through it, and its password if no SFTP connection has it.
pub async fn release(name: &str) -> Result<()> {
    let hop = Hop::parse(name)?;
    let config = xcmd_core::config::load()?;
    if users(&config, &hop) > 0 || entry(&config, &hop).is_none() {
        return Ok(());
    }
    xcmd_core::config::update(|config| {
        // (Unless one was added meanwhile.)
        if users(config, &hop) == 0 {
            if let Some(table) = config.get_mut(TABLE).and_then(toml::Value::as_table_mut) {
                table.retain(|name, _| Hop::parse(name).as_ref().ok() != Some(&hop));
            }
        }
        Ok(())
    })?;
    if !sftp(&config).iter().any(|(_, h, _)| h.account() == hop.account()) {
        super::password(&hop.account()).forget().await?;
    }
    Ok(())
}

// ---------------------------------------------------------------- the form

const HOST: &str = "ssh_host";
const PORT: &str = "ssh_port";
const USERNAME: &str = "ssh_username";
const IDENTITY_FILE: &str = "ssh_identity_file";

/// The section of a connection's form for its tunnel, `open` or not.
pub fn section(open: bool) -> FormSection {
    FormSection { key: TABLE.into(), label: "SSH tunnel".into(), open, summary: format!("{{{USERNAME}}}@{{{HOST}}}"), empty: "none".into() }
}

/// The section's fields, with what was entered in them already (`values`).
/// Suggested are the SSH servers used before, and those of saved SFTP
/// connections.
pub fn fields(values: &BTreeMap<String, String>) -> Result<Vec<FormField>> {
    let field = |key: &str, label: &str, value: &str| FormField {
        key: key.into(),
        label: label.into(),
        value: values.get(key).map_or(value, String::as_str).to_owned(),
        section: Some(TABLE.into()),
        ..Default::default()
    };
    Ok(vec![
        FormField { suggestions: suggestions([HOST, PORT, USERNAME, IDENTITY_FILE], true)?, ..field(HOST, "Host", "") },
        field(PORT, "Port", "22"),
        field(USERNAME, "Username", ""),
        field(IDENTITY_FILE, "Private key file", ""),
    ])
}

/// The saved SSH servers as suggestions that fill in the fields `keys`: the
/// host, the port, the username and the private key file. With `also_sftp`,
/// those of SFTP connections too. Then the hosts in `~/.ssh/config`; for a
/// connection's own fields, with the section's filled in for one that is
/// reached through another.
pub fn suggestions(keys: [&str; 4], also_sftp: bool) -> Result<Vec<Suggestion>> {
    let config = xcmd_core::config::load()?;
    let mut all: Vec<(String, Hop, Entry)> = hops(&config).into_iter().map(|(hop, entry)| (hop.name(), hop, entry)).collect();
    if also_sftp {
        for (name, hop, entry) in sftp(&config) {
            if !all.iter().any(|(_, h, _)| *h == hop) {
                all.push((format!("{} (SFTP: {name})", hop.name()), hop, entry));
            }
        }
    }
    let filled = |keys: [&str; 4], hop: Hop, identity_file: Option<String>| {
        let values = [hop.host, hop.port.to_string(), hop.username, identity_file.unwrap_or_default()];
        keys.map(str::to_owned).into_iter().zip(values).collect::<BTreeMap<_, _>>()
    };
    let known: Vec<Hop> = all.iter().map(|(_, hop, _)| hop.clone()).collect();
    let mut suggestions: Vec<Suggestion> = all.into_iter().map(|(label, hop, entry)| Suggestion { label, values: filled(keys, hop, entry.identity_file) }).collect();
    let own = keys[0] == HOST;
    for host in super::config::hosts() {
        // One behind another can't be gone through itself.
        if known.contains(&host.server) || (own && host.jump.is_some()) {
            continue;
        }
        let mut values = filled(keys, host.server.clone(), host.identity_file);
        if !own {
            // A connection's server: also how it is reached.
            match host.jump {
                Some((jump, key)) => values.extend(filled([HOST, PORT, USERNAME, IDENTITY_FILE], jump, key)),
                None => {
                    values.insert(HOST.into(), String::new());
                }
            }
        }
        suggestions.push(Suggestion { label: format!("{} (ssh: {})", host.server.name(), host.alias), values });
    }
    Ok(suggestions)
}

/// The SSH server entered in the section and its private key file. None
/// without a host: no tunnel.
pub fn entered(values: &BTreeMap<String, String>) -> Result<Option<(Hop, Option<String>)>> {
    let value = |key: &str| values.get(key).map_or("", |v| v.trim());
    if value(HOST).is_empty() {
        return Ok(None);
    }
    let hop = Hop::new(value(USERNAME), value(HOST), value(PORT).parse().unwrap_or(0))?;
    Ok(Some((hop, Some(value(IDENTITY_FILE).to_owned()).filter(|f| !f.is_empty()))))
}

/// What a form's answer says of the tunnel, once the rest is right: its SSH
/// server, saved (see [`save`]), if one is entered. Or, as `Err`, what to
/// say when asking again, with the section open.
pub async fn accept(values: &BTreeMap<String, String>, job: &mut Job) -> Result<std::result::Result<Option<String>, String>> {
    match entered(values) {
        Err(error) => Ok(Err(error.message)),
        Ok(None) => Ok(Ok(None)),
        Ok(Some((hop, key))) => match save(&hop, key.as_deref(), job).await? {
            true => Ok(Ok(Some(hop.name()))),
            false => Ok(Err("The SSH server's key wasn't changed.".into())),
        },
    }
}

/// The setting as Properties shows it.
pub fn declared() -> PropDecl {
    PropDecl::new(TABLE, "SSH tunnel", PropType::Text, crate::settings::CONNECTION)
        .edit()
        .only(Kind::Dir)
        .hint("the SSH server to go through: user@host or user@host:port; empty: none")
}

/// The setting as Properties changes it: a [`Hop`]'s name, or none.
pub fn edited(change: &PropChange) -> Result<Option<String>> {
    let text = crate::settings::text(TABLE, change)?;
    if text.is_empty() { Ok(None) } else { Ok(Some(Hop::parse(&text)?.name())) }
}

/// Saves the SSH server entered. If other connections go through it with
/// another private key, asks first; false: not to be changed.
pub async fn save(hop: &Hop, identity_file: Option<&str>, job: &mut Job) -> Result<bool> {
    adopt(hop)?;
    let config = xcmd_core::config::load()?;
    let before = entry(&config, hop).unwrap_or_default().identity_file;
    if before.as_deref() == identity_file {
        return Ok(true);
    }
    let others = users(&config, hop);
    if others > 0 {
        let key = |file: Option<&str>| file.map_or("your SSH agent and the usual keys".to_owned(), str::to_owned);
        let who = if others == 1 { "Another connection goes".to_owned() } else { format!("{others} other connections go") };
        let answer = job
            .form(
                "Change the SSH server's key?",
                format!("{who} through {}, logging in with {}. This changes it to {} for all of them.", hop.name(), key(before.as_deref()), key(identity_file)),
                Vec::new(),
                vec![Choice::new("change", "Change for all"), Choice::new("back", "Back")],
            )
            .await?;
        if answer.choice != "change" {
            return Ok(false);
        }
    }
    update(hop, |entry| match identity_file {
        Some(file) => {
            entry.insert("identity_file".into(), file.into());
        }
        None => {
            entry.remove("identity_file");
        }
    })?;
    Ok(true)
}

// ---------------------------------------------------------- the forwarding

/// The connection to an SSH server, as long as something goes through it.
struct Open {
    server: Server,
    client: Weak<Client>,
}

/// One per SSH server, by name: what goes through the same one shares its
/// connection, and waits while it is being made.
type Slots = AsyncMutex<HashMap<String, Arc<AsyncMutex<Option<Open>>>>>;

fn slots() -> &'static Slots {
    static SLOTS: OnceLock<Slots> = OnceLock::new();
    SLOTS.get_or_init(Default::default)
}

/// The connection to SSH server `name` (see [`Hop`]), made if there is none.
/// It lasts as long as what is returned.
// (Boxed: connecting may go through a tunnel, and this connects.)
pub fn tunnel<'a>(name: &'a str, job: &'a mut Job) -> Pin<Box<dyn Future<Output = Result<Arc<Client>>> + Send + 'a>> {
    Box::pin(async move {
        let hop = Hop::parse(name)?;
        let slot = slots().lock().await.entry(hop.name()).or_default().clone();
        let mut slot = tokio::select! {
            slot = slot.lock_owned() => slot,
            _ = job.cancelled() => return Err(Failure::cancelled()),
        };
        let mut server = hop.server()?;
        if let Some(open) = slot.as_ref().filter(|open| open.server == server) {
            if let Some(client) = open.client.upgrade().filter(|c| !c.handle.is_closed()) {
                return Ok(client);
            }
        }
        *slot = None;
        let saved = |fingerprint: &str| {
            update(&hop, |entry| {
                entry.insert("host_key".into(), fingerprint.into());
            })
        };
        let client = connect(&server, job, saved).await.map_err(|error| match error.code {
            code::CANCELLED => error,
            code => Failure::new(code, format!("SSH tunnel through {name}: {}", error.message)),
        })?;
        server.host_key = Some(client.host_key.clone());
        let client = Arc::new(client);
        *slot = Some(Open { server, client: Arc::downgrade(&client) });
        Ok(client)
    })
}

impl Client {
    /// A connection from this SSH server on to `host` (as it knows it).
    pub async fn open(&self, host: &str, port: u16) -> Result<Box<dyn Stream>> {
        let opened = tokio::time::timeout(TIMEOUT, self.handle.channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0));
        let why = match opened.await {
            Ok(Ok(channel)) => return Ok(Box::new(channel.into_stream())),
            Ok(Err(russh::Error::ChannelOpenFailure(ChannelOpenFailure::AdministrativelyProhibited))) => {
                format!("The SSH server doesn't allow forwarding to {host}:{port}. Ask its administrator about AllowTcpForwarding and PermitOpen.")
            }
            Ok(Err(russh::Error::ChannelOpenFailure(ChannelOpenFailure::ConnectFailed))) => {
                format!("The SSH server can't connect to {host}:{port}. The address is as seen from the SSH server.")
            }
            Ok(Err(error)) => format!("The SSH server didn't forward to {host}:{port}: {error}"),
            Err(_) => format!("The SSH server didn't connect to {host}:{port} in time."),
        };
        Err(Failure::new("connection", why))
    }
}

/// For a client that only takes an address: a port on this computer that
/// goes on to `host` (as the SSH server knows it) for one connection, to be
/// made at once. The tunnel lasts as long as that connection.
pub async fn local(client: &Arc<Client>, host: &str, port: u16) -> Result<u16> {
    // First, so that a failure is this one's error, not the client's.
    let mut stream = client.open(host, port).await?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let local = listener.local_addr()?.port();
    let client = client.clone();
    tokio::spawn(async move {
        let accepted = tokio::time::timeout(TIMEOUT, listener.accept()).await;
        drop(listener);
        if let Ok(Ok((mut socket, _))) = accepted {
            socket.set_nodelay(true).ok();
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
        }
        drop(client);
    });
    Ok(local)
}

/// For a client that connects to an address, and again when it needs to: a
/// port on this computer that goes on to a server (as the SSH server knows
/// it) for as long as this is kept.
pub struct Forward {
    pub port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Forward {
    pub async fn start(client: &Arc<Client>, host: &str, port: u16) -> Result<Self> {
        // The first connection's, so that a failure is this one's error.
        let mut first = Some(client.open(host, port).await?);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let local = listener.local_addr()?.port();
        let (client, host) = (client.clone(), host.to_owned());
        let task = tokio::spawn(async move {
            // (They end with this.)
            let mut going = tokio::task::JoinSet::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                while going.try_join_next().is_some() {}
                let (first, client, host) = (first.take(), client.clone(), host.clone());
                going.spawn(async move {
                    socket.set_nodelay(true).ok();
                    let stream = match first {
                        Some(stream) => Ok(stream),
                        None => client.open(&host, port).await,
                    };
                    if let Ok(mut stream) = stream {
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                    }
                });
            }
        });
        Ok(Self { port: local, task })
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a process and folder of its own (the settings).
    #[test]
    fn a_local_port_goes_through_the_tunnel_once() {
        const CHILD: &str = "XCMD_TEST_KIT_TUNNEL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let data = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "ssh::tunnel::tests::a_local_port_goes_through_the_tunnel_once", "--nocapture"])
                .env(CHILD, "1")
                .env(xcmd_core::config::CONFIG_DIR_VAR, data.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        use crate::ssh::testing::TestServer;
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            // It sends back what it gets, until the end.
            // With as little room as Windows' connections have.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(16 * 1024).unwrap();
            socket.set_send_buffer_size(16 * 1024).unwrap();
            socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
            let echo = socket.listen(16).unwrap();
            let port = echo.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = echo.accept().await {
                    tokio::spawn(async move {
                        let (mut read, mut write) = socket.split();
                        let _ = tokio::io::copy(&mut read, &mut write).await;
                    });
                }
            });
            let server = TestServer::start(&[("echo.example", 7, port)]).await;
            let settings = server.settings();
            xcmd_core::config::update(|config| {
                *config = settings.parse().unwrap();
                Ok(())
            })
            .unwrap();
            let (mut job, handle) = Job::detached(1);
            handle.leave(); // Nothing is asked.
            let client = tunnel(&server.name(), &mut job).await.unwrap();
            for text in ["one", "two"] {
                let local = local(&client, "echo.example", 7).await.unwrap();
                let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", local)).await.unwrap();
                socket.write_all(text.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
                let mut back = String::new();
                socket.read_to_string(&mut back).await.unwrap();
                assert_eq!(back, text);
                assert!(tokio::net::TcpStream::connect(("127.0.0.1", local)).await.is_err(), "for one connection only");
            }
            assert_eq!(server.forwarded.load(Ordering::Relaxed), 2);
            // Much, both ways at once: more than any buffer or window.
            let much: Vec<u8> = (0..12_000_000u32).map(|n| (n % 251) as u8).collect();
            let port = local(&client, "echo.example", 7).await.unwrap();
            let (mut read, mut write) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap().into_split();
            let sent = much.clone();
            tokio::spawn(async move {
                write.write_all(&sent).await.unwrap();
                write.shutdown().await.unwrap();
            });
            // Read only once everything on the way is full: from then on,
            // each waits for the next.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let mut back = Vec::new();
            tokio::time::timeout(TIMEOUT, read.read_to_end(&mut back)).await.expect("it doesn't stall").unwrap();
            assert!(back == much);
            let error = local(&client, "nowhere.example", 7).await.unwrap_err();
            assert!(error.message.contains("can't connect to nowhere.example:7"), "{}", error.message);

            // A port that stays takes several, and goes when it is dropped.
            let forward = Forward::start(&client, "echo.example", 7).await.unwrap();
            for text in ["one", "two"] {
                let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", forward.port)).await.unwrap();
                socket.write_all(text.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
                let mut back = String::new();
                socket.read_to_string(&mut back).await.unwrap();
                assert_eq!(back, text);
            }
            let port = forward.port;
            drop(forward);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err());
            assert!(Forward::start(&client, "nowhere.example", 7).await.is_err());

            // Used while anything holds it, and made again after.
            assert!(Arc::ptr_eq(&client, &tunnel(&server.name(), &mut job).await.unwrap()));
            assert_eq!(server.logins.load(Ordering::Relaxed), 1);
            drop(client);
            tunnel(&server.name(), &mut job).await.unwrap();
            assert_eq!(server.logins.load(Ordering::Relaxed), 2);
        });
    }

    #[test]
    fn ssh_servers_are_named_by_user_host_and_port() {
        let name = |text: &str| Hop::parse(text).map(|h| h.name());
        for (text, expected) in [
            ("alice@Bastion.example.com", "alice@bastion.example.com"),
            (" alice@bastion:22 ", "alice@bastion"),
            ("alice@bastion:2222", "alice@bastion:2222"),
            ("alice@corp@bastion", "alice@corp@bastion"),
            ("alice@::1", "alice@[::1]"),
            ("alice@[::1]:2222", "alice@[::1]:2222"),
        ] {
            assert_eq!(name(text).unwrap(), expected, "{text}");
            assert_eq!(name(expected).unwrap(), expected, "reads what it writes");
        }
        for bad in ["", "bastion", "@bastion", "alice@", "alice@bastion:", "alice@bastion:0", "alice@bastion:70000", "alice@two words", "alice@[::1", "alice@[::1]x"] {
            assert!(name(bad).is_err(), "{bad}");
        }
        assert!(Hop::new("alice", "bob@bastion", 22).is_err());
        assert_eq!(Hop::parse("alice@Bastion").unwrap().account(), "alice@bastion:22");
    }

    #[test]
    fn what_is_entered_in_the_section() {
        let values = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<BTreeMap<_, _>>();
        assert_eq!(entered(&values(&[(PORT, "22")])).unwrap(), None);
        assert_eq!(entered(&values(&[(HOST, " "), (USERNAME, "alice")])).unwrap(), None, "no host: no tunnel");
        let (hop, key) = entered(&values(&[(HOST, "bastion"), (PORT, "2222"), (USERNAME, "alice"), (IDENTITY_FILE, " ")])).unwrap().unwrap();
        assert_eq!((hop.name().as_str(), key), ("alice@bastion:2222", None));
        for bad in [&[(HOST, "bastion"), (PORT, "22")][..], &[(HOST, "bastion"), (USERNAME, "a"), (PORT, "x")], &[(HOST, "a@b"), (USERNAME, "a"), (PORT, "22")]] {
            assert!(entered(&values(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn connections_of_all_plugins_share_ssh_servers() {
        let config: toml::Table = r#"
            [ssh."alice@Bastion"]
            host_key = "SHA256:b"
            from_a_later_version = 1
            [ssh."not one"]
            [plugin.mysql.connections.shop]
            server = "db"
            ssh = "alice@bastion:22"
            [plugin.sftp.connections.inner]
            host = "inner"
            port = 22
            username = "bob"
            ssh = "alice@bastion"
            [plugin.sftp.connections.box]
            host = "Box"
            port = 2222
            username = "carol"
            host_key = "SHA256:c"
            identity_file = "~/k"
        "#
        .parse()
        .unwrap();
        let hop = Hop::parse("alice@bastion").unwrap();
        assert_eq!(users(&config, &hop), 2);
        assert_eq!(entry(&config, &hop).unwrap().host_key.as_deref(), Some("SHA256:b"));
        assert_eq!(hops(&config).len(), 1);
        let sftp = sftp(&config);
        assert_eq!(sftp.len(), 1, "not one that goes through a tunnel itself");
        assert_eq!((sftp[0].1.name().as_str(), sftp[0].2.identity_file.as_deref()), ("carol@box:2222", Some("~/k")));
    }
}
