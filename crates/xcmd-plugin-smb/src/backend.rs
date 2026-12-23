//! SMB connections: their settings, forms and Properties.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use smb2::{ClientConfig, ErrorKind, SmbClient};
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::{self, new_name_problem, optional, Backend, ConnectError, CONNECTION};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, root_icon, Choice, ColumnDef, ColumnType, Kind, PluginInfo, PropChange, PropDecl, PropType, PropValue, Value};

use crate::session::Smb;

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
        Ok(Config { host: host.to_owned(), port, username: username.to_owned(), domain: domain.to_owned() })
    }

    fn account(&self) -> String {
        if self.domain.is_empty() { self.username.clone() } else { format!("{}\\{}", self.domain, self.username) }
    }
}

pub struct Backend_;

pub const STORE: Store = Store { id: "smb", label: "SMB" };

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
            ],
            true,
        );
        PluginInfo { root_icon: Some(root_icon::NETWORK.into()), ..info }
    }

    async fn ask_new(&self, name: Option<&str>, job: &mut Job) -> Result<(String, Config)> {
        let note = "The server's name or address (as in \\\\server). Type the username as DOMAIN\\name for a domain account; leave it empty to sign in as a guest. A password is asked for when the server wants one.";
        let mut values = [String::new(), String::new(), "445".to_owned(), String::new()];
        let mut message = note.to_owned();
        loop {
            let mut fields = Vec::new();
            if name.is_none() {
                fields.push(field("name", "Name", &values[0]));
            }
            fields.push(field("host", "Server", &values[1]));
            fields.push(optional("port", "Port", &values[2]));
            fields.push(optional("username", "Username", &values[3]));
            let answer = job.form("New SMB connection", message.clone(), fields, vec![Choice::new("save", "Save")]).await?;
            if answer.choice != "save" {
                return Err(Failure::cancelled());
            }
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
                Ok(config) => return Ok((chosen, config)),
                Err(problem) => message = format!("{problem}\n{note}"),
            }
        }
    }

    fn root_values(&self, c: &Config) -> Vec<Value> {
        let address = if c.port == 445 { format!("\\\\{}", c.host) } else { format!("\\\\{}:{}", c.host, c.port) };
        vec![Value::Text(address), Value::Text(if c.username.is_empty() { "Guest".into() } else { c.account() })]
    }

    fn props(&self, c: &Config) -> Vec<(String, PropValue)> {
        vec![
            ("host".into(), PropValue::Text(c.host.clone())),
            ("port".into(), PropValue::Int(i64::from(c.port))),
            ("username".into(), PropValue::Text(c.username.clone())),
            ("domain".into(), PropValue::Text(c.domain.clone())),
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
                other => return Err(Failure::new(code::INVALID_VALUE, format!("{other} isn't a setting of an SMB connection"))),
            }
        }
        if new.host.is_empty() || new.host.contains(char::is_whitespace) {
            return Err(Failure::new(code::INVALID_VALUE, "Enter the server's name or address"));
        }
        Ok(new)
    }

    fn secret(&self, c: &Config) -> Option<Secret> {
        (!c.username.is_empty()).then(|| Secret::new("xcmd.smb", format!("{}@{}", c.account(), c.host.to_lowercase())))
    }

    async fn connect(&self, c: &Config, password: Option<&str>) -> std::result::Result<Smb, ConnectError> {
        if !c.username.is_empty() && password.is_none() {
            return Err(ConnectError::Password(None));
        }
        let config = ClientConfig {
            addr: format!("{}:{}", c.host, c.port),
            timeout: Duration::from_secs(20),
            username: c.username.clone(),
            password: password.unwrap_or_default().to_owned(),
            domain: c.domain.clone(),
            auto_reconnect: true,
            compression: true,
            dfs_enabled: true,
            dfs_target_overrides: Default::default(),
        };
        match SmbClient::connect(config).await {
            Ok(client) => Ok(Smb::new(client)),
            Err(e) if e.kind() == ErrorKind::AuthRequired && !c.username.is_empty() => Err(ConnectError::Password(Some(e.to_string()))),
            Err(e) if e.kind() == ErrorKind::AuthRequired || e.kind() == ErrorKind::SigningRequired => {
                Err(ConnectError::Failed(Failure::new(code::ACCESS_DENIED, "The server allows no guests: enter a username in the connection's settings")))
            }
            Err(e) => Err(ConnectError::Failed(crate::session::failure(e, &format!("Cannot connect to {}", c.host)))),
        }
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
}
