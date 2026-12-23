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
    /// Where to register an app, for the message when there is none.
    const HELP: &'static str;
    type Session: Session;

    fn endpoints() -> Endpoints;
    fn session(api: Arc<Api>) -> Self::Session;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Names the connection's saved sign-in (its refresh token).
    pub key: String,
    /// This connection's own app, if not the plugin's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

pub struct Cloud<S>(PhantomData<S>);

fn new_key() -> String {
    let mut bytes = [0u8; 12];
    getrandom::getrandom(&mut bytes).expect("the system's random numbers");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl<S: Service> Cloud<S> {
    fn client(config: &Config) -> Result<Client> {
        let setting = |key: &str| S::STORE.setting(key).ok().flatten().and_then(|v| v.as_str().map(str::to_owned)).filter(|v| !v.is_empty());
        let id = config.client_id.clone().or_else(|| setting("client_id")).or_else(|| S::BUILT_IN.map(str::to_owned).filter(|v| !v.is_empty()));
        let id = id.ok_or_else(|| Failure::new(code::UNSUPPORTED, format!("{} needs an app registration of yours: {}", S::STORE.label, S::HELP)))?;
        let secret = setting("client_secret").or_else(|| S::BUILT_IN_SECRET.map(str::to_owned).filter(|v| !v.is_empty()));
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
        let note = format!("You sign in in your browser when the connection opens; nothing else is needed here. The app (client ID) is the plugin's unless you name one of your own. {}", S::HELP);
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
            return Ok((chosen, Config { key: new_key(), client_id: Some(values[1].clone()).filter(|c| !c.is_empty()) }));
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
        }
        Ok(new)
    }

    fn secret(&self, c: &Config) -> Option<Secret> {
        Some(Secret::new(format!("xcmd.{}", S::PACKAGE), c.key.clone()))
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
