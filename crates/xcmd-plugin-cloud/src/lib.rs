//! Cloud drives: OneDrive, Dropbox and Google Drive, each a file system of
//! its own (packages `onedrive`, `dropbox`, `gdrive`), on the kit's server
//! file system. Signing in is OAuth in the browser; the refresh token goes
//! to the OS credential store.
//!
//! The apps are the user's own registrations (or the build's):
//! `[plugin.<id>] client_id` (and `client_secret` for Google), a
//! connection's own `client_id`, or `XCMD_<ID>_CLIENT_ID` when building.

pub mod api;
pub mod dropbox;
pub mod gdrive;
pub mod oauth;
pub mod onedrive;

#[cfg(test)]
mod tests;

use std::marker::PhantomData;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::{self, new_name_problem, optional, Backend, ConnectError, Remote, Session, CONNECTION};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, item_icon, root_icon, Choice, Kind, PluginInfo, PropChange, PropDecl, PropType, PropValue, Value};

use crate::api::Api;
use crate::oauth::{Client, Endpoints};

/// A cloud service.
pub trait Service: Send + Sync + 'static {
    const STORE: Store;
    /// The executable's name, for messages on stderr.
    const PROGRAM: &'static str;
    /// Its package (`onedrive`).
    const PACKAGE: &'static str;
    /// The client id the build carries, if any.
    const BUILT_IN: Option<&'static str>;
    const BUILT_IN_SECRET: Option<&'static str> = None;
    const REQUIRES_CLIENT_SECRET: bool = false;
    /// Where to register an app, for the message when there is none.
    const HELP: &'static str;
    type Session: Session;

    fn endpoints() -> Endpoints;
    fn session(api: Arc<Api>) -> Self::Session;
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Names the connection's saved sign-in (its refresh token).
    pub key: String,
    /// This connection's own app, if not the plugin's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_id: Option<String>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("key", &self.key)
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "[redacted]"))
            .field("client_secret_id", &self.client_secret_id)
            .finish()
    }
}

pub struct Cloud<S>(PhantomData<S>);

fn new_key() -> String {
    let mut bytes = [0u8; 12];
    getrandom::getrandom(&mut bytes).expect("the system's random numbers");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl<S: Service> Cloud<S> {
    fn client(config: &Config) -> Result<Client> {
        let settings = S::STORE.settings()?.unwrap_or_default();
        let setting = |key: &str| -> Result<Option<String>> {
            match settings.get(key) {
                None => Ok(None),
                Some(value) => value.as_str().map(|s| Some(s.to_owned()).filter(|s| !s.is_empty()))
                    .ok_or_else(|| Failure::new("configuration", format!("{} {key} must be a string", S::STORE.label))),
            }
        };
        let configured_id = setting("client_id")?;
        let id = config.client_id.clone().filter(|v| !v.is_empty()).or_else(|| configured_id.clone())
            .or_else(|| S::BUILT_IN.map(str::to_owned).filter(|v| !v.is_empty()));
        let id = id.ok_or_else(|| Failure::new(code::UNSUPPORTED, format!("{} needs an app registration of yours: {}", S::STORE.label, S::HELP)))?;
        let configured_secret = setting("client_secret")?
            .filter(|_| configured_id.as_deref().is_none_or(|configured| configured == id));
        let secret = config.client_secret.as_ref().filter(|s| !s.is_empty())
            .filter(|_| config.client_secret_id.as_deref() == Some(id.as_str())).cloned()
            .or(configured_secret)
            .or_else(|| (S::BUILT_IN == Some(id.as_str())).then_some(S::BUILT_IN_SECRET).flatten().map(str::to_owned).filter(|v| !v.is_empty()));
        Ok(Client { id, secret })
    }
}

impl<S: Service> Backend for Cloud<S> {
    type Config = Config;
    type Session = S::Session;
    const STORE: Store = S::STORE;

    fn program(&self) -> &'static str {
        S::PROGRAM
    }

    fn info(&self) -> PluginInfo {
        let info = server::info(
            S::STORE.label,
            S::PACKAGE,
            Vec::new(),
            vec![PropDecl::new("client_id", "App (client ID)", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("empty: the plugin's")],
            true,
        );
        // Its connections are accounts, not servers.
        PluginInfo { root_icon: Some(root_icon::CLOUD.into()), root_item_icon: Some(item_icon::USER.into()), ..info }
    }

    async fn ask_new(&self, name: Option<&str>, job: &mut Job) -> Result<(String, Config)> {
        let note = format!("You sign in in your browser when the connection opens. The app (client ID) is the plugin's unless you name one of your own. {}", S::HELP);
        let mut message = note.clone();
        let mut values = [String::new(), String::new()];
        loop {
            let mut fields = Vec::new();
            if name.is_none() {
                fields.push(field("name", "Name", &values[0]));
            }
            fields.push(optional("client_id", "App (client ID)", &values[1]));
            let answer = job.form(&format!("New {} connection", S::STORE.label), message.clone(), fields, vec![Choice::new("save", "Save")]).await?;
            if answer.choice != "save" {
                return Err(Failure::cancelled());
            }
            let get = |k: &str| answer.values.get(k).cloned().unwrap_or_default().trim().to_owned();
            values = [get("name"), get("client_id")];
            let chosen = name.map_or_else(|| values[0].clone(), str::to_owned);
            if name.is_none() {
                if let Some(problem) = new_name_problem(&S::STORE, &chosen)? {
                    message = format!("{problem}\n{note}");
                    continue;
                }
            }
            return Ok((chosen, Config { key: new_key(), client_id: Some(values[1].clone()).filter(|c| !c.is_empty()), client_secret: None, client_secret_id: None }));
        }
    }

    fn root_values(&self, _: &Config) -> Vec<Value> {
        Vec::new()
    }

    fn props(&self, c: &Config) -> Vec<(String, PropValue)> {
        vec![("client_id".into(), PropValue::Text(c.client_id.clone().unwrap_or_default()))]
    }

    fn edit(&self, c: &Config, set: &[(String, PropChange)]) -> Result<Config> {
        let mut new = c.clone();
        for (key, change) in set {
            match key.as_str() {
                "client_id" => new.client_id = Some(server::text(key, change)?).filter(|v| !v.is_empty()),
                other => return Err(Failure::new(code::INVALID_VALUE, format!("{other} isn't a setting of this connection"))),
            }
        }
        // Another app: its own sign-in.
        if new.client_id != c.client_id {
            new.key = new_key();
            new.client_secret = None;
            new.client_secret_id = None;
        }
        Ok(new)
    }

    fn secret(&self, c: &Config) -> Option<Secret> {
        Some(Secret::new(format!("xcmd.{}", S::PACKAGE), c.key.clone()))
    }

    async fn prepare(&self, config: &mut Config, job: &mut Job) -> Result<()> {
        if !S::REQUIRES_CLIENT_SECRET {
            return Ok(());
        }
        let client = Self::client(config)?;
        if client.secret.is_some() {
            return Ok(());
        }
        let mut message = format!("Enter the client secret for app {}. It will be saved as plaintext in settings.toml.", client.id);
        loop {
            let answer = job.form(
                "Google Drive client secret",
                message.clone(),
                vec![xcmd_protocol::FormField { secret: true, ..field("client_secret", "Client secret", "") }],
                vec![Choice::new("save", "Save and continue")],
            ).await?;
            if answer.choice != "save" {
                return Err(Failure::cancelled());
            }
            let secret = answer.values.get("client_secret").map(|s| s.trim()).unwrap_or_default();
            if !secret.is_empty() {
                config.client_secret = Some(secret.to_owned());
                config.client_secret_id = Some(client.id);
                return Ok(());
            }
            message = "A client secret is required. It will be saved as plaintext in settings.toml.".into();
        }
    }

    async fn connect(&self, config: &Config, refresh: Option<&str>) -> std::result::Result<S::Session, ConnectError> {
        let client = Self::client(config)?;
        let Some(refresh) = refresh else { return Err(ConnectError::Password(None)) };
        let api = Api::connect(S::endpoints(), client, self.secret(config), refresh).await?;
        Ok(S::session(Arc::new(api)))
    }

    async fn sign_in(&self, config: &Config, job: &mut Job) -> Result<Option<String>> {
        let client = Self::client(config)?;
        let tokens = oauth::sign_in(&S::endpoints(), &client, job, |url| webbrowser::open(url).is_ok()).await?;
        let refresh = tokens.refresh.ok_or_else(|| Failure::new(code::ACCESS_DENIED, "Signed in, but the service gave no lasting sign-in (refresh token)"))?;
        Ok(Some(refresh))
    }

    fn trust(&self, c: &Config, _: &str) -> Config {
        c.clone()
    }
}

fn run<S: Service>() -> std::io::Result<()> {
    xcmd_plugin_kit::run(Remote::new(Cloud::<S>(PhantomData)))
}

pub fn run_onedrive() -> std::io::Result<()> {
    run::<onedrive::OneDrive>()
}

pub fn run_dropbox() -> std::io::Result<()> {
    run::<dropbox::Dropbox>()
}

pub fn run_gdrive() -> std::io::Result<()> {
    run::<gdrive::GoogleDrive>()
}

/// A file a connection's session uploads in parts: the next `n` bytes.
pub(crate) fn chunk(file: &mut std::fs::File, n: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::with_capacity(n as usize);
    file.take(n).read_to_end(&mut bytes)?;
    if (bytes.len() as u64) < n {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "The staged file is shorter than its size"));
    }
    Ok(bytes)
}
