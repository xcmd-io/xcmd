//! WebDAV connections: their settings, forms and Properties.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::{self, new_name_problem, optional, Backend, ConnectError, CONNECTION};
use xcmd_plugin_kit::ssh::tunnel::{self, Forward};
use xcmd_plugin_kit::ssh::{self, Client};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, root_icon, Choice, ColumnDef, ColumnType, Kind, PluginInfo, PropChange, PropDecl, PropType, PropValue, Value};

use crate::dav::{Dav, Inner};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// The folder the connection shows (`https://host/remote.php/dav/files/me/`).
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    /// The fingerprint of a certificate the user trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// An `http://` URL the user agreed to use without encryption.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unencrypted: bool,
    /// The SSH server it goes through (`user@host`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
}

/// `url` as a WebDAV folder's URL: `https://` added if no scheme is given,
/// and a `/` after its path.
pub fn folder_url(url: &str) -> std::result::Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Enter the server's URL".into());
    }
    let url = if url.contains("://") { url.to_owned() } else { format!("https://{url}") };
    let mut parsed = url::Url::parse(&url).map_err(|e| format!("“{url}” isn't a URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("“{url}” isn't an http:// or https:// URL"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Enter the username in its own field, not in the URL".into());
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    if !parsed.path().ends_with('/') {
        let path = format!("{}/", parsed.path());
        parsed.set_path(&path);
    }
    Ok(parsed.to_string())
}

pub struct Backend_;

pub const STORE: Store = Store { id: "webdav", label: "WebDAV" };

fn decls() -> Vec<PropDecl> {
    vec![
        PropDecl::new("url", "URL", PropType::Text, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("username", "Username", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("empty: no sign-in"),
        PropDecl::new("certificate", "Trusted certificate", PropType::Text, CONNECTION)
            .only(Kind::Dir)
            .hint("one the user trusted that no authority vouches for; verified again when the server or tunnel changes"),
        tunnel::declared(),
    ]
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().map(|u| format!("{}:{}", u.host_str().unwrap_or_default(), u.port_or_known_default().unwrap_or(0))).unwrap_or_default()
}

async fn open(config: &Config, password: Option<&str>, forward: Option<Forward>) -> std::result::Result<Dav, ConnectError> {
    if config.url.starts_with("http://") && !config.unencrypted {
        return Err(ConnectError::Unencrypted);
    }
    let inner = Inner::new(config, password, forward)?;
    let inner = tokio::task::spawn_blocking(move || inner.check().map(|()| inner)).await.map_err(|_| Failure::new("io", "Connecting failed"))??;
    Ok(Dav::new(inner))
}

impl Backend for Backend_ {
    type Config = Config;
    type Session = Dav;
    const STORE: Store = STORE;

    fn program(&self) -> &'static str {
        "xcmd-plugin-webdav"
    }

    fn info(&self) -> PluginInfo {
        let info = server::info(
            "WebDAV",
            "webdav",
            vec![
                ColumnDef { width: Some(240.0), ..ColumnDef::new("address", "Address", ColumnType::Text) },
                ColumnDef { width: Some(104.0), ..ColumnDef::new("login", "Login", ColumnType::Text) },
            ],
            decls(),
            true,
        );
        PluginInfo { root_icon: Some(root_icon::GLOBE.into()), ..info }
    }

    async fn ask_new(&self, name: Option<&str>, job: &mut Job) -> Result<(String, Config)> {
        let note = "The URL of the folder to show, as your server's help gives it: for Nextcloud and ownCloud, https://host/remote.php/dav/files/USERNAME/ (with an app password). A password is asked for when the server wants one.";
        let mut values = [String::new(), String::new(), String::new()];
        let mut message = note.to_owned();
        let (mut entered, mut tunnel_open) = (BTreeMap::new(), false);
        loop {
            let mut fields = Vec::new();
            if name.is_none() {
                fields.push(field("name", "Name", &values[0]));
            }
            fields.push(field("url", "URL", &values[1]));
            fields.push(optional("username", "Username", &values[2]));
            fields.extend(tunnel::fields(&entered)?);
            let sections = vec![tunnel::section(std::mem::take(&mut tunnel_open))];
            let answer = job.form_with("New WebDAV connection", message.clone(), sections, fields, vec![Choice::new("save", "Save")]).await?;
            if answer.choice != "save" {
                return Err(Failure::cancelled());
            }
            entered.clone_from(&answer.values);
            let get = |k: &str| answer.values.get(k).cloned().unwrap_or_default().trim().to_owned();
            values = [get("name"), get("url"), get("username")];
            let chosen = name.map_or_else(|| values[0].clone(), str::to_owned);
            if name.is_none() {
                if let Some(problem) = new_name_problem(&STORE, &chosen)? {
                    message = format!("{problem}\n{note}");
                    continue;
                }
            }
            match folder_url(&values[1]) {
                Ok(url) => match tunnel::accept(&entered, job).await? {
                    Ok(ssh) => return Ok((chosen, Config { url, username: values[2].clone(), certificate: None, unencrypted: false, ssh })),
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
        vec![Value::Text(ssh::via(c.url.clone(), c.ssh.as_deref())), Value::Text(if c.username.is_empty() { "None".into() } else { c.username.clone() })]
    }

    fn props(&self, c: &Config) -> Vec<(String, PropValue)> {
        vec![
            ("url".into(), PropValue::Text(c.url.clone())),
            ("username".into(), PropValue::Text(c.username.clone())),
            ("certificate".into(), PropValue::Text(c.certificate.clone().unwrap_or_else(|| "None".into()))),
            ("ssh".into(), PropValue::Text(c.ssh.clone().unwrap_or_default())),
        ]
    }

    fn edit(&self, c: &Config, set: &[(String, PropChange)]) -> Result<Config> {
        let mut new = c.clone();
        for (key, change) in set {
            match key.as_str() {
                "url" => new.url = folder_url(&server::text(key, change)?).map_err(|e| Failure::new(code::INVALID_VALUE, e))?,
                "username" => new.username = server::text(key, change)?,
                "ssh" => new.ssh = tunnel::edited(change)?,
                other => return Err(Failure::new(code::INVALID_VALUE, format!("{other} isn't a setting of a WebDAV connection"))),
            }
        }
        // Another server: its certificate is verified again, and plain
        // HTTP agreed to again.
        if host_of(&new.url) != host_of(&c.url) || new.ssh != c.ssh {
            new.certificate = None;
            new.unencrypted = false;
        }
        Ok(new)
    }

    fn secret(&self, c: &Config) -> Option<Secret> {
        (!c.username.is_empty()).then(|| Secret::new("xcmd.webdav", ssh::via(format!("{}@{}", c.username, host_of(&c.url)), c.ssh.as_deref())))
    }

    async fn connect(&self, config: &Config, password: Option<&str>) -> std::result::Result<Dav, ConnectError> {
        open(config, password, None).await
    }

    fn ssh<'a>(&self, c: &'a Config) -> Option<&'a str> {
        c.ssh.as_deref()
    }

    async fn connect_through(&self, config: &Config, password: Option<&str>, client: &Arc<Client>) -> std::result::Result<Dav, ConnectError> {
        let url = url::Url::parse(&config.url).map_err(|e| Failure::new(code::INVALID_PATH, format!("{}: {e}", config.url)))?;
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let forward = Forward::start(client, host, url.port_or_known_default().unwrap_or(443)).await?;
        open(config, password, Some(forward)).await
    }

    fn trust(&self, c: &Config, fingerprint: &str) -> Config {
        Config { certificate: Some(fingerprint.to_owned()), ..c.clone() }
    }

    fn allow_unencrypted(&self, c: &Config) -> Config {
        Config { unencrypted: true, ..c.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(folder_url("cloud.example.com/remote.php/dav/files/me").unwrap(), "https://cloud.example.com/remote.php/dav/files/me/");
        assert_eq!(folder_url("http://nas:5005").unwrap(), "http://nas:5005/");
        assert_eq!(folder_url("https://x/a?b#c").unwrap(), "https://x/a/");
        assert!(folder_url("ftp://x/").is_err());
        assert!(folder_url("https://me:pw@x/").is_err());
        assert!(folder_url("").is_err());
        assert_eq!(host_of("https://x/a/"), "x:443");
    }
}
