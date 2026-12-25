//! SMB connections: their settings, forms and Properties.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use smb2::{ClientConfig, ErrorKind, SmbClient};
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::{self, new_name_problem, optional, Backend, ConnectError, CONNECTION};
use xcmd_plugin_kit::ssh::tunnel::{self, Forward};
use xcmd_plugin_kit::ssh::{self, Client};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, root_icon, Choice, ColumnDef, ColumnType, Kind, PluginInfo, PropChange, PropDecl, PropType, PropValue, Value};

use crate::session::{Onward, Smb};

fn default_port() -> u16 {
    445
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Empty: guest.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    /// The Windows domain (or workgroup) of the account; empty: the server's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub domain: String,
    /// The SSH server it goes through (`user@host`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
    /// Other servers it may sign in to, where DFS links lead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dfs_servers: Vec<String>,
}

impl Config {
    /// `DOMAIN\user` or `user@domain` typed as the username: split.
    fn from_form(host: &str, port: &str, username: &str) -> std::result::Result<Config, String> {
        let host = host.trim().trim_start_matches("smb://").trim_start_matches(r"\\").trim_end_matches(['/', '\\']);
        let host = host.split(['/', '\\']).next().unwrap_or_default();
        if host.is_empty() || host.contains(char::is_whitespace) {
            return Err("Enter the server's name or address".into());
        }
        let port = if port.trim().is_empty() { 445 } else { port.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or("The port must be a number from 1 to 65535")? };
        let username = username.trim();
        let (domain, username) = match username.split_once('\\') {
            Some((d, u)) => (d, u),
            None => ("", username),
        };
        Ok(Config { host: host.to_owned(), port, username: username.to_owned(), domain: domain.to_owned(), ssh: None, dfs_servers: Vec::new() })
    }

    fn account(&self) -> String {
        if self.domain.is_empty() { self.username.clone() } else { format!("{}\\{}", self.domain, self.username) }
    }
}

pub struct Backend_;

pub const STORE: Store = Store { id: "smb", label: "SMB" };

async fn open(c: &Config, password: Option<&str>, forward: Option<Forward>) -> std::result::Result<Smb, ConnectError> {
    if !c.username.is_empty() && password.is_none() {
        return Err(ConnectError::Password(None));
    }
    let onward = Onward::new(&c.dfs_servers);
    let config = |username: &str| ClientConfig {
        addr: forward.as_ref().map_or_else(|| format!("{}:{}", c.host, c.port), |f| format!("127.0.0.1:{}", f.port)),
        timeout: Duration::from_secs(20),
        username: username.to_owned(),
        password: password.unwrap_or_default().to_owned(),
        domain: c.domain.clone(),
        auto_reconnect: true,
        // (It would connect to other servers past the tunnel.)
        dfs_enabled: forward.is_none(),
        dfs_target_policy: onward.policy(),
        ..Default::default()
    };
    let mut connected = SmbClient::connect(config(&c.username)).await;
    // Some servers take guests by that name, but nobody without a name.
    if c.username.is_empty() && connected.as_ref().is_err_and(|e| matches!(e.kind(), ErrorKind::AuthRequired | ErrorKind::AccessDenied)) {
        connected = SmbClient::connect(config("Guest")).await;
    }
    match connected {
        Ok(client) => Ok(Smb::new(client, forward, onward)),
        // (Taken for a guest: as servers do with a wrong password.)
        Err(e) if matches!(e.kind(), ErrorKind::AuthRequired | ErrorKind::GuestSessionRefused) && !c.username.is_empty() => Err(ConnectError::Password(Some(e.to_string()))),
        Err(e) if matches!(e.kind(), ErrorKind::AuthRequired | ErrorKind::SigningRequired) => {
            Err(ConnectError::Failed(Failure::new(code::ACCESS_DENIED, "The server allows no guests: enter a username in the connection's settings")))
        }
        Err(e) => Err(ConnectError::Failed(crate::session::failure(e, &format!("Cannot connect to {}", c.host)))),
    }
}

impl Backend for Backend_ {
    type Config = Config;
    type Session = Smb;
    const STORE: Store = STORE;

    fn program(&self) -> &'static str {
        "xcmd-plugin-smb"
    }

    fn info(&self) -> PluginInfo {
        let info = server::info(
            "SMB",
            "smb",
            vec![
                ColumnDef { width: Some(160.0), ..ColumnDef::new("address", "Server", ColumnType::Text) },
                ColumnDef { width: Some(140.0), ..ColumnDef::new("login", "Login", ColumnType::Text) },
            ],
            vec![
                PropDecl::new("host", "Server", PropType::Text, CONNECTION).edit().only(Kind::Dir),
                PropDecl::new("port", "Port", PropType::Number, CONNECTION).edit().only(Kind::Dir),
                PropDecl::new("username", "Username", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("empty: guest"),
                PropDecl::new("domain", "Domain", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("empty: the server's own accounts"),
                PropDecl::new("dfs_servers", "Other servers", PropType::Text, CONNECTION)
                    .edit()
                    .only(Kind::Dir)
                    .hint("those DFS links may lead to: it signs in there with the same password; separated by commas"),
                tunnel::declared(),
            ],
            true,
        );
        PluginInfo { root_icon: Some(root_icon::NETWORK.into()), ..info }
    }

    async fn ask_new(&self, name: Option<&str>, job: &mut Job) -> Result<(String, Config)> {
        let note = "The server's name or address (as in \\\\server). Type the username as DOMAIN\\name for a domain account; leave it empty to sign in as a guest. A password is asked for when the server wants one.";
        let mut values = [String::new(), String::new(), "445".to_owned(), String::new()];
        let mut message = note.to_owned();
        let (mut entered, mut tunnel_open) = (BTreeMap::new(), false);
        loop {
            let mut fields = Vec::new();
            if name.is_none() {
                fields.push(field("name", "Name", &values[0]));
            }
            fields.push(field("host", "Server", &values[1]));
            fields.push(optional("port", "Port", &values[2]));
            fields.push(optional("username", "Username", &values[3]));
            fields.extend(tunnel::fields(&entered)?);
            let sections = vec![tunnel::section(std::mem::take(&mut tunnel_open))];
            let answer = job.form_with("New SMB connection", message.clone(), sections, fields, vec![Choice::new("save", "Save")]).await?;
            if answer.choice != "save" {
                return Err(Failure::cancelled());
            }
            entered.clone_from(&answer.values);
            let get = |k: &str| answer.values.get(k).cloned().unwrap_or_default().trim().to_owned();
            values = [get("name"), get("host"), get("port"), get("username")];
            let chosen = name.map_or_else(|| values[0].clone(), str::to_owned);
            if name.is_none() {
                if let Some(problem) = new_name_problem(&STORE, &chosen)? {
                    message = format!("{problem}\n{note}");
                    continue;
                }
            }
            match Config::from_form(&values[1], &values[2], &values[3]) {
                Ok(config) => match tunnel::accept(&entered, job).await? {
                    Ok(ssh) => return Ok((chosen, Config { ssh, ..config })),
                    Err(problem) => {
                        message = format!("{problem}\n{note}");
                        tunnel_open = true;
                    }
                },
                Err(problem) => message = format!("{problem}\n{note}"),
            }
        }
    }

    fn root_values(&self, c: &Config) -> Vec<Value> {
        let address = if c.port == 445 { format!("\\\\{}", c.host) } else { format!("\\\\{}:{}", c.host, c.port) };
        vec![Value::Text(ssh::via(address, c.ssh.as_deref())), Value::Text(if c.username.is_empty() { "Guest".into() } else { c.account() })]
    }

    fn props(&self, c: &Config) -> Vec<(String, PropValue)> {
        vec![
            ("host".into(), PropValue::Text(c.host.clone())),
            ("port".into(), PropValue::Int(i64::from(c.port))),
            ("username".into(), PropValue::Text(c.username.clone())),
            ("domain".into(), PropValue::Text(c.domain.clone())),
            ("dfs_servers".into(), PropValue::Text(c.dfs_servers.join(", "))),
            ("ssh".into(), PropValue::Text(c.ssh.clone().unwrap_or_default())),
        ]
    }

    fn edit(&self, c: &Config, set: &[(String, PropChange)]) -> Result<Config> {
        let mut new = c.clone();
        for (key, change) in set {
            match key.as_str() {
                "host" => new.host = server::text(key, change)?,
                "port" => new.port = server::port(change)?,
                "username" => new.username = server::text(key, change)?,
                "domain" => new.domain = server::text(key, change)?,
                "dfs_servers" => {
                    new.dfs_servers = server::text(key, change)?.split([',', ' ']).filter(|s| !s.is_empty()).map(str::to_lowercase).collect();
                }
                "ssh" => new.ssh = tunnel::edited(change)?,
                other => return Err(Failure::new(code::INVALID_VALUE, format!("{other} isn't a setting of an SMB connection"))),
            }
        }
        if new.host.is_empty() || new.host.contains(char::is_whitespace) {
            return Err(Failure::new(code::INVALID_VALUE, "Enter the server's name or address"));
        }
        Ok(new)
    }

    fn secret(&self, c: &Config) -> Option<Secret> {
        (!c.username.is_empty()).then(|| Secret::new("xcmd.smb", ssh::via(format!("{}@{}", c.account(), c.host.to_lowercase()), c.ssh.as_deref())))
    }

    async fn connect(&self, c: &Config, password: Option<&str>) -> std::result::Result<Smb, ConnectError> {
        open(c, password, None).await
    }

    fn ssh<'a>(&self, c: &'a Config) -> Option<&'a str> {
        c.ssh.as_deref()
    }

    async fn connect_through(&self, c: &Config, password: Option<&str>, client: &Arc<Client>) -> std::result::Result<Smb, ConnectError> {
        let forward = Forward::start(client, &c.host, c.port).await?;
        open(c, password, Some(forward)).await
    }

    fn allow_server(&self, c: &Config, server: &str) -> Config {
        let mut new = c.clone();
        new.dfs_servers.push(server.to_owned());
        new
    }

    fn trust(&self, c: &Config, _: &str) -> Config {
        c.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_and_accounts() {
        let c = Config::from_form(r"\\nas\photos", "", r"HOME\me").unwrap();
        assert_eq!((c.host.as_str(), c.port, c.domain.as_str(), c.username.as_str()), ("nas", 445, "HOME", "me"));
        assert_eq!(Config::from_form("smb://10.0.0.5/", "4450", "").unwrap().port, 4450);
        assert!(Config::from_form("", "", "").is_err());
        assert_eq!(c.account(), r"HOME\me");
    }

    /// In a process of its own, with its own settings and saved passwords.
    #[test]
    fn a_server_behind_an_ssh_server() {
        const CHILD: &str = "XCMD_TEST_TUNNEL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let data = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "backend::tests::a_server_behind_an_ssh_server", "--nocapture"])
                .env(CHILD, "1")
                .env("XCMD_CONFIG_DIR", data.path())
                .env("XCMD_SECRETS", "file")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        use tokio::io::AsyncReadExt;
        use xcmd_plugin_kit::server::Session;
        use xcmd_plugin_kit::ssh::testing::TestServer;
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            // It hears an SMB client, and hangs up.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let to = listener.local_addr().unwrap().port();
            let heard = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut start = [0; 8];
                socket.read_exact(&mut start).await.unwrap();
                start
            });
            // A real one, where there is one: its port here, with a share
            // `files` for user/secret.
            let real: Option<u16> = std::env::var("XCMD_TEST_SMB_PORT").ok().and_then(|p| p.parse().ok());
            let bastion = TestServer::start(&[("nas.internal", 445, to), ("real.internal", 445, real.unwrap_or(1))]).await;
            let file = std::path::PathBuf::from(std::env::var_os("XCMD_CONFIG_DIR").unwrap()).join("settings.toml");
            std::fs::write(&file, bastion.settings()).unwrap();
            let port = bastion.port.to_string();
            let (mut job, handle) = Job::detached(1);
            handle.answer(1, "save", &[("name", "nas"), ("host", r"\\nas.internal"), ("username", "user"), ("ssh_host", "127.0.0.1"), ("ssh_port", &port), ("ssh_username", "tester")]);
            handle.leave();
            let (_, config) = Backend_.ask_new(None, &mut job).await.unwrap();
            assert_eq!(Backend_.ssh(&config), Some(bastion.name().as_str()));
            assert_eq!(Backend_.secret(&config).unwrap().account, format!("user@nas.internal via {}", bastion.name()));

            let client = tunnel::tunnel(&bastion.name(), &mut job).await.unwrap();
            assert!(Backend_.connect_through(&config, Some("secret"), &client).await.is_err());
            assert_eq!(&heard.await.unwrap()[4..], b"\xfeSMB");
            let lost = Config { host: "lost.internal".into(), ..config.clone() };
            assert!(matches!(Backend_.connect_through(&lost, Some("secret"), &client).await, Err(ConnectError::Failed(e)) if e.message.contains("can't connect to lost.internal:445")));

            if real.is_some() {
                let config = Config { host: "real.internal".into(), ..config };
                let smb = Backend_.connect_through(&config, Some("secret"), &client).await.ok().unwrap();
                assert!(smb.list("/", &job).await.unwrap().iter().any(|s| s.name.eq_ignore_ascii_case("files")));
                let large: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
                let mut file = tempfile::tempfile().unwrap();
                std::io::Write::write_all(&mut file, &large).unwrap();
                std::io::Seek::rewind(&mut file).unwrap();
                smb.write("/files/large", file, large.len() as u64, &xcmd_plugin_kit::server::Expect::Absent, None, &job).await.unwrap();
                let (meta, _) = smb.read("/files/large", 0, 0, None).await.unwrap();
                let mut back = Vec::new();
                while back.len() < large.len() {
                    let part = smb.read("/files/large", back.len() as u64, 1 << 20, Some(&meta.revision)).await.unwrap().1;
                    assert!(!part.is_empty());
                    back.extend(part);
                }
                assert!(back == large);
                // Replaced in one step, with its time.
            let mut file = tempfile::tempfile().unwrap();
            std::io::Write::write_all(&mut file, b"new").unwrap();
            std::io::Seek::rewind(&mut file).unwrap();
            smb.write("/files/large", file, 3, &xcmd_plugin_kit::server::Expect::Revision(meta.revision), Some(1_600_000_000), &job).await.unwrap();
            assert_eq!(smb.read("/files/large", 0, 9, None).await.unwrap().1, b"new");
            assert_eq!(smb.stat("/files/large").await.unwrap().unwrap().mtime, Some(1_600_000_000));
            smb.remove_file("/files/large").await.unwrap();
            smb.mkdir("/files/sub").await.unwrap();
            assert!(!smb.remove_tree("/files/sub").await.unwrap(), "not a link");
            smb.remove_dir("/files/sub").await.unwrap();
            assert!(smb.stat("/files/sub").await.unwrap().is_none());
            // With symbolic links in it (Samba 4.23 or later; earlier ones
            // don't say what is a link): `outer/folder` to `real`, and
            // `outer/file` to `real/inside`, which stay when `outer` goes.
            if smb.stat("/files/outer").await.unwrap().is_some() {
                let folder = smb.stat("/files/outer/folder").await.unwrap().unwrap();
                assert!(folder.link && folder.directory, "{folder:?}");
                assert_eq!(smb.list("/files/outer/folder", &job).await.unwrap().len(), 1);
                let file = smb.stat("/files/outer/file").await.unwrap().unwrap();
                assert!(file.link && !file.directory && file.size == Some(4), "{file:?}");
                assert_eq!(smb.read("/files/outer/file", 0, 9, None).await.unwrap().1, b"kept");
                crate::backend::STORE.insert("nas", &config).unwrap();
                let plugin = Arc::new(xcmd_plugin_kit::server::Remote::new(Backend_));
                let (delete, handle) = Job::detached(9);
                handle.answer(1, "connect", &[("password", "secret")]);
                let request = xcmd_protocol::Request::Delete { id: 9, path: "/nas/files".into(), names: vec!["outer".into()], trash: false };
                let direct = Config { host: "127.0.0.1".into(), port: real.unwrap(), ssh: None, ..config.clone() };
                STORE.replace("nas", &config, &direct, "changed").unwrap();
                xcmd_plugin_kit::Plugin::handle(plugin, request, delete).await.unwrap();
                assert!(smb.stat("/files/outer").await.unwrap().is_none());
                assert_eq!(smb.read("/files/real/inside", 0, 9, None).await.unwrap().1, b"kept");
            }
            }
        });
    }
}
