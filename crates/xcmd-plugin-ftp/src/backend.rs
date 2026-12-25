//! FTP connections: their settings, forms and Properties.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::{self, new_name_problem, optional, Backend, ConnectError, CONNECTION};
use xcmd_plugin_kit::ssh::{self, tunnel, Client};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, root_icon, Choice, ColumnDef, ColumnType, Kind, PluginInfo, PropChange, PropDecl, PropType, PropValue, Value};

use crate::client::Control;
use crate::session::Ftp;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    /// `AUTH TLS` on the usual port (FTPES).
    #[default]
    Explicit,
    /// TLS from the start (FTPS, port 990).
    Implicit,
    None,
}

impl Encryption {
    fn key(self) -> &'static str {
        match self {
            Encryption::Explicit => "explicit",
            Encryption::Implicit => "implicit",
            Encryption::None => "none",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Encryption::Explicit => "TLS",
            Encryption::Implicit => "Implicit TLS",
            Encryption::None => "None",
        }
    }
}

fn default_port() -> u16 {
    21
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Empty: anonymous.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default)]
    pub encryption: Encryption,
    /// The fingerprint of a certificate the user trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// The SSH server it goes through (`user@host`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
}

impl Config {
    /// A host as typed: `ftps://host:990` is implicit TLS, `ftp://host`
    /// explicit; a port in it wins.
    fn from_address(address: &str, port: &str, username: &str) -> std::result::Result<Config, String> {
        let address = address.trim();
        let (encryption, rest) = match address.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("ftps") => (Encryption::Implicit, rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("ftp") || scheme.eq_ignore_ascii_case("ftpes") => (Encryption::Explicit, rest),
            Some((scheme, _)) => return Err(format!("“{scheme}://” isn't an FTP address")),
            None => (Encryption::Explicit, address),
        };
        let host_port = rest.split('/').next().unwrap_or_default();
        let (host, typed_port) = match host_port.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') || h.starts_with('[') => (h.trim_matches(['[', ']']), Some(p)),
            _ => (host_port, None),
        };
        if host.is_empty() || host.contains(char::is_whitespace) {
            return Err("Enter the server's host name".into());
        }
        let port = typed_port.unwrap_or(port.trim());
        let port = if port.is_empty() { if encryption == Encryption::Implicit { 990 } else { 21 } } else { port.parse::<u16>().ok().filter(|p| *p > 0).ok_or("The port must be a number from 1 to 65535")? };
        let encryption = if port == 990 { Encryption::Implicit } else { encryption };
        Ok(Config { host: host.to_owned(), port, username: username.trim().to_owned(), encryption, certificate: None, ssh: None })
    }

    fn address(&self) -> String {
        let user = if self.username.is_empty() { String::new() } else { format!("{}@", self.username) };
        format!("{user}{}:{}", self.host, self.port)
    }
}

pub struct Backend_;

pub const STORE: Store = Store { id: "ftp", label: "FTP" };

fn decls() -> Vec<PropDecl> {
    vec![
        PropDecl::new("host", "Hostname", PropType::Text, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("port", "Port", PropType::Number, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("username", "Username", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("empty: anonymous"),
        PropDecl::new("encryption", "Encryption", PropType::Choice, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .choices(&[("explicit", "TLS (explicit, AUTH TLS)"), ("implicit", "TLS from the start (port 990)"), ("none", "None")]),
        PropDecl::new("certificate", "Trusted certificate", PropType::Text, CONNECTION)
            .only(Kind::Dir)
            .hint("one the user trusted that no authority vouches for; verified again when the hostname, port or tunnel changes"),
        tunnel::declared(),
    ]
}

impl Backend for Backend_ {
    type Config = Config;
    type Session = Ftp;
    const STORE: Store = STORE;

    fn program(&self) -> &'static str {
        "xcmd-plugin-ftp"
    }

    fn info(&self) -> PluginInfo {
        let info = server::info(
            "FTP",
            "ftp",
            vec![
                ColumnDef { width: Some(180.0), ..ColumnDef::new("address", "Address", ColumnType::Text) },
                ColumnDef { width: Some(96.0), ..ColumnDef::new("encryption", "Encryption", ColumnType::Text) },
            ],
            decls(),
            true,
        );
        PluginInfo { root_icon: Some(root_icon::GLOBE.into()), ..info }
    }

    async fn ask_new(&self, name: Option<&str>, job: &mut Job) -> Result<(String, Config)> {
        let (mut values, note) = ([String::new(), String::new(), "21".to_owned(), String::new()], "Leave the username empty to sign in anonymously. A password is asked for when the server wants one. Connections are encrypted (TLS); if the server can't, you're asked first.");
        let mut message = note.to_owned();
        let (mut entered, mut tunnel_open) = (BTreeMap::new(), false);
        loop {
            let mut fields = Vec::new();
            if name.is_none() {
                fields.push(field("name", "Name", &values[0]));
            }
            fields.push(field("host", "Hostname", &values[1]));
            fields.push(optional("port", "Port", &values[2]));
            fields.push(optional("username", "Username", &values[3]));
            fields.extend(tunnel::fields(&entered)?);
            let sections = vec![tunnel::section(std::mem::take(&mut tunnel_open))];
            let answer = job.form_with("New FTP connection", message.clone(), sections, fields, vec![Choice::new("save", "Save")]).await?;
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
            match Config::from_address(&values[1], &values[2], &values[3]) {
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

    fn root_values(&self, config: &Config) -> Vec<Value> {
        vec![Value::Text(ssh::via(config.address(), config.ssh.as_deref())), Value::Text(config.encryption.label().into())]
    }

    fn props(&self, c: &Config) -> Vec<(String, PropValue)> {
        vec![
            ("host".into(), PropValue::Text(c.host.clone())),
            ("port".into(), PropValue::Int(i64::from(c.port))),
            ("username".into(), PropValue::Text(c.username.clone())),
            ("encryption".into(), PropValue::Text(c.encryption.key().into())),
            ("certificate".into(), PropValue::Text(c.certificate.clone().unwrap_or_else(|| "None".into()))),
            ("ssh".into(), PropValue::Text(c.ssh.clone().unwrap_or_default())),
        ]
    }

    fn edit(&self, c: &Config, set: &[(String, PropChange)]) -> Result<Config> {
        let mut new = c.clone();
        for (key, change) in set {
            match key.as_str() {
                "host" => new.host = server::text(key, change)?,
                "username" => new.username = server::text(key, change)?,
                "port" => new.port = server::port(change)?,
                "encryption" => {
                    new.encryption = match server::text(key, change)?.as_str() {
                        "explicit" => Encryption::Explicit,
                        "implicit" => Encryption::Implicit,
                        "none" => Encryption::None,
                        other => return Err(Failure::new(code::INVALID_VALUE, format!("Unknown encryption {other:?}"))),
                    }
                }
                "ssh" => new.ssh = tunnel::edited(change)?,
                other => return Err(Failure::new(code::INVALID_VALUE, format!("{other} isn't a setting of an FTP connection"))),
            }
        }
        if new.host.is_empty() || new.host.contains(char::is_whitespace) {
            return Err(Failure::new(code::INVALID_VALUE, "Enter the server's host name"));
        }
        // Another server: its certificate is verified again.
        if !new.host.eq_ignore_ascii_case(&c.host) || new.port != c.port || new.ssh != c.ssh {
            new.certificate = None;
        }
        Ok(new)
    }

    fn secret(&self, c: &Config) -> Option<Secret> {
        (!c.username.is_empty()).then(|| Secret::new("xcmd.ftp", ssh::via(c.address(), c.ssh.as_deref())))
    }

    async fn connect(&self, config: &Config, password: Option<&str>) -> std::result::Result<Ftp, ConnectError> {
        let control = Control::connect(config, password, None).await?;
        Ok(Ftp::open(config, password, None, control).await?)
    }

    fn ssh<'a>(&self, c: &'a Config) -> Option<&'a str> {
        c.ssh.as_deref()
    }

    async fn connect_through(&self, config: &Config, password: Option<&str>, client: &Arc<Client>) -> std::result::Result<Ftp, ConnectError> {
        let control = Control::connect(config, password, Some(client)).await?;
        Ok(Ftp::open(config, password, Some(client.clone()), control).await?)
    }

    fn trust(&self, c: &Config, fingerprint: &str) -> Config {
        Config { certificate: Some(fingerprint.to_owned()), ..c.clone() }
    }

    fn allow_unencrypted(&self, c: &Config) -> Config {
        Config { encryption: Encryption::None, ..c.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let c = Config::from_address("ftp.example.com", "", "me").unwrap();
        assert_eq!((c.host.as_str(), c.port, c.encryption), ("ftp.example.com", 21, Encryption::Explicit));
        let c = Config::from_address("ftps://files.example.com/pub", "21", "").unwrap();
        assert_eq!((c.port, c.encryption), (21, Encryption::Implicit));
        assert_eq!(Config::from_address("ftps://x", "", "").unwrap().port, 990);
        assert_eq!(Config::from_address("x:2121", "21", "").unwrap().port, 2121);
        assert_eq!(Config::from_address("x", "990", "").unwrap().encryption, Encryption::Implicit);
        assert!(Config::from_address("http://x", "", "").is_err());
        assert!(Config::from_address("", "", "").is_err());
        assert!(Config::from_address("x", "port", "").is_err());
        assert_eq!(Config::from_address("[::1]:21", "", "").unwrap().host, "::1");
    }
}
