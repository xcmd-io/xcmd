use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::ssh;

use crate::{code, Choice, Failure, FormField, Job, Result};

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
    /// The one private key to log in with (`~` = home, relative = in
    /// `~/.ssh`). Unset: the agent's keys and the usual ones in `~/.ssh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    /// `false`: never ask the SSH agent. Unset means true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<bool>,
    /// The SSH server to go through (`user@host`, `user@host:port`), which
    /// `[ssh]` has more about. The host is then as that server knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
}

impl Connection {
    pub fn validate(&self) -> Result<()> {
        if self.host.trim().is_empty()
            || self
                .host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            || self.port == 0
            || self.username.trim().is_empty()
            || self.username.chars().any(char::is_control)
        {
            return Err(Failure::new(
                code::INVALID_NAME,
                "Enter a hostname, a port from 1 to 65535, and a username",
            ));
        }
        if self
            .identity_file
            .as_deref()
            .is_some_and(|f| f.trim().is_empty() || f.chars().any(char::is_control))
        {
            return Err(Failure::new(
                code::INVALID_NAME,
                "The private key file must be a path, or left empty",
            ));
        }
        if let Some(ssh) = &self.ssh {
            ssh::tunnel::Hop::parse(ssh)?;
        }
        Ok(())
    }

    pub fn uses_agent(&self) -> bool {
        self.agent != Some(false)
    }

    /// The Login column: what the connection is set to log in with.
    pub fn login(&self) -> String {
        match (&self.identity_file, self.uses_agent()) {
            (Some(file), _) => file
                .rsplit(['/', '\\'])
                .next()
                .filter(|n| !n.is_empty())
                .unwrap_or(file)
                .to_owned(),
            (None, true) => "Agent and keys".into(),
            (None, false) => "Keys".into(),
        }
    }

    pub fn credential_id(&self) -> String {
        ssh::account_through(&self.username, &self.host, self.port, self.ssh.as_deref())
    }

    /// Its saved password: one per account, shared by connections to it.
    pub fn secret(&self) -> Secret {
        ssh::password(&self.credential_id())
    }

    /// The server, as the kit connects to it.
    pub fn server(&self) -> ssh::Server {
        ssh::Server {
            service: "SFTP",
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            host_key: self.host_key.clone(),
            identity_file: self.identity_file.clone(),
            agent: self.uses_agent(),
            through: self.ssh.clone(),
        }
    }
}

pub fn load() -> Result<BTreeMap<String, Connection>> {
    let config = xcmd_core::config::load()?;
    let Some(plugin) = config.get("plugin") else {
        return Ok(BTreeMap::new());
    };
    let plugin = plugin
        .as_table()
        .ok_or_else(|| Failure::new("configuration", "Expected a plugin configuration table"))?;
    let Some(sftp) = plugin.get("sftp") else {
        return Ok(BTreeMap::new());
    };
    let sftp = sftp
        .as_table()
        .ok_or_else(|| Failure::new("configuration", "Expected an SFTP configuration table"))?;
    let Some(connections) = sftp.get("connections") else {
        return Ok(BTreeMap::new());
    };
    let connections: BTreeMap<String, Connection> = connections
        .clone()
        .try_into()
        .map_err(|_| Failure::new("configuration", "Invalid SFTP connection configuration"))?;
    for (name, connection) in &connections {
        validate_name(name)?;
        connection.validate()?;
    }
    Ok(connections)
}

/// The saved connections' names in the user's order (`[plugin.sftp]
/// order`, set with Alt+↑ / Alt+↓ in xcmd), then those it doesn't list,
/// by name.
pub fn names() -> Result<Vec<String>> {
    let names = load()?.into_keys().collect();
    Ok(ordered(names, &saved_order()?))
}

fn saved_order() -> Result<Vec<String>> {
    let config = xcmd_core::config::load()?;
    Ok(config
        .get("plugin")
        .and_then(|p| p.get("sftp"))
        .and_then(|s| s.get("order"))
        .and_then(toml::Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default())
}

/// `names` (by name) in `order`: those it lists first, as it lists them
/// (once each), then the rest. Names it lists that are gone are left out.
fn ordered(names: Vec<String>, order: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for n in order {
        if names.contains(n) && !out.contains(n) {
            out.push(n.clone());
        }
    }
    for n in names {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// The connections in the order `names` (all of them, each once), as
/// the user put them.
pub fn reorder(names: &[String]) -> Result<()> {
    let existing = load()?;
    let unique: std::collections::HashSet<&String> = names.iter().collect();
    if names.len() != existing.len() || unique.len() != names.len() || names.iter().any(|n| !existing.contains_key(n)) {
        return Err(Failure::new(code::INVALID_PATH, "The connections changed meanwhile; read the list again"));
    }
    xcmd_core::config::update(|config| {
        let sftp = table(table(config, "plugin")?, "sftp")?;
        let order = names.iter().map(|n| toml::Value::String(n.clone())).collect();
        sftp.insert("order".into(), toml::Value::Array(order));
        Ok(())
    })
    .map_err(config_error)
}

fn table<'a>(parent: &'a mut toml::Table, key: &str) -> std::io::Result<&'a mut toml::Table> {
    parent
        .entry(key.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| std::io::Error::other("Invalid SFTP configuration table"))
}

pub fn insert(name: &str, connection: &Connection) -> Result<()> {
    validate_name(name)?;
    connection.validate()?;
    xcmd_core::config::update(|config| {
        let connections = table(table(table(config, "plugin")?, "sftp")?, "connections")?;
        if connections.contains_key(name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "Connection name already exists",
            ));
        }
        let value = toml::Value::try_from(connection)
            .map_err(|_| std::io::Error::other("Cannot serialize SFTP connection"))?;
        connections.insert(name.to_owned(), value);
        Ok(())
    })
    .map_err(config_error)
}

pub fn trust(name: &str, connection: &Connection, fingerprint: &str) -> Result<()> {
    xcmd_core::config::update(|config| {
        let connections = table(table(table(config, "plugin")?, "sftp")?, "connections")?;
        let value = connections.get_mut(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Connection was removed")
        })?;
        let current: Connection = value
            .clone()
            .try_into()
            .map_err(|_| std::io::Error::other("Invalid SFTP connection configuration"))?;
        if current != *connection {
            return Err(std::io::Error::other(
                "Connection changed while verifying its server key",
            ));
        }
        let mut trusted = current;
        trusted.host_key = Some(fingerprint.to_owned());
        *value = toml::Value::try_from(trusted)
            .map_err(|_| std::io::Error::other("Cannot serialize SFTP connection"))?;
        Ok(())
    })
    .map_err(config_error)
}

/// Saves the edited settings of connection `name` (Properties). `before`
/// is what the edit started from: if the configuration has changed since,
/// nothing is written. When the account (user, host, port) changes, its
/// saved password is forgotten unless another connection uses it, as when
/// a connection is removed.
pub async fn edit(name: &str, before: &Connection, after: &Connection) -> Result<()> {
    after
        .validate()
        .map_err(|error| Failure::new(code::INVALID_VALUE, error.message))?;
    xcmd_core::config::update(|config| {
        let connections = table(table(table(config, "plugin")?, "sftp")?, "connections")?;
        let value = connections.get_mut(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Connection was removed")
        })?;
        let current: Connection = value
            .clone()
            .try_into()
            .map_err(|_| std::io::Error::other("Invalid SFTP connection configuration"))?;
        if current != *before {
            return Err(std::io::Error::other(
                "The connection changed meanwhile; open its properties again",
            ));
        }
        *value = toml::Value::try_from(after)
            .map_err(|_| std::io::Error::other("Cannot serialize SFTP connection"))?;
        Ok(())
    })
    .map_err(config_error)?;
    let old = before.credential_id();
    if let Some(ssh) = &after.ssh {
        ssh::tunnel::adopt(&ssh::tunnel::Hop::parse(ssh)?)?;
    }
    if after.credential_id() != old
        && !load()?.values().any(|c| c.credential_id() == old)
        && !ssh::tunnel::is_hop(&old)?
    {
        before.secret().forget().await?;
    }
    Ok(())
}

pub fn rename(name: &str, to: &str) -> Result<()> {
    validate_name(to)?;
    xcmd_core::config::update(|config| {
        let sftp = table(table(config, "plugin")?, "sftp")?;
        // Its place in the user's order goes with it.
        if let Some(toml::Value::Array(order)) = sftp.get_mut("order") {
            for v in order.iter_mut().filter(|v| v.as_str() == Some(name)) {
                *v = toml::Value::String(to.to_owned());
            }
        }
        let connections = table(sftp, "connections")?;
        if connections.contains_key(to) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "Connection name already exists",
            ));
        }
        let value = connections.remove(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Connection not found")
        })?;
        connections.insert(to.to_owned(), value);
        Ok(())
    })
    .map_err(config_error)
}

pub async fn remove(name: &str) -> Result<()> {
    let mut connections = load()?;
    let connection = connections
        .remove(name)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "Connection not found"))?;
    // Renaming a bookmark does not change its credential. Other bookmarks to
    // the same account continue to use it after this bookmark is removed.
    if !connections
        .values()
        .any(|c| c.credential_id() == connection.credential_id())
        && !ssh::tunnel::is_hop(&connection.credential_id())?
    {
        connection.secret().forget().await?;
    }
    xcmd_core::config::update(|config| {
        let connections = table(table(table(config, "plugin")?, "sftp")?, "connections")?;
        connections.remove(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Connection not found")
        })?;
        Ok(())
    })
    .map_err(config_error)?;
    if let Some(ssh) = &connection.ssh {
        ssh::tunnel::release(ssh).await?;
    }
    Ok(())
}

fn config_error(error: std::io::Error) -> Failure {
    let code = match error.kind() {
        std::io::ErrorKind::AlreadyExists => code::EXISTS,
        std::io::ErrorKind::NotFound => code::NOT_FOUND,
        _ => "configuration",
    };
    Failure::new(code, error.to_string())
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.chars().any(char::is_control)
    {
        Err(Failure::new(
            code::INVALID_NAME,
            "Connection names must be nonempty and cannot contain / or control characters",
        ))
    } else {
        Ok(())
    }
}

fn field(key: &str, label: &str, value: &str) -> FormField {
    FormField {
        key: key.into(),
        label: label.into(),
        value: value.into(),
        secret: false,
        required: true,
        ..Default::default()
    }
}

pub async fn create(name: &str, job: &mut Job) -> Result<()> {
    validate_name(name)?;
    if load()?.contains_key(name) {
        return Err(Failure::new(code::EXISTS, "Connection name already exists"));
    }
    ask_new(Some(name), job).await.map(|_| ())
}

/// New connection… from the drive menu: the form asks for its name too
/// (checked as F7's is: a name the connections root takes, not one taken).
/// Returns the name.
pub async fn create_from_form(job: &mut Job) -> Result<String> {
    ask_new(None, job).await
}

/// Asks for a new connection's host, port and user (and, without `name`,
/// its name) until they are valid or the form is cancelled, and saves it.
async fn ask_new(name: Option<&str>, job: &mut Job) -> Result<String> {
    let mut values = BTreeMap::from([
        ("name".into(), String::new()),
        ("host".into(), String::new()),
        ("port".into(), "22".into()),
        ("username".into(), String::new()),
        ("identity_file".into(), String::new()),
    ]);
    let mut tunnel_open = false;
    let note = "Leave the private key empty to use your SSH agent and the usual keys in ~/.ssh. \
A password is requested only if the server needs one, and saved only in the OS credential store.";
    let mut message = match name {
        Some(name) => format!("Connection: {name}\n{note}"),
        None => note.to_owned(),
    };
    loop {
        let mut fields = Vec::new();
        if name.is_none() {
            fields.push(field("name", "Name", &values["name"]));
        }
        fields.push(FormField {
            suggestions: ssh::tunnel::suggestions(["host", "port", "username", "identity_file"], false)?,
            ..field("host", "Hostname", &values["host"])
        });
        fields.push(field("port", "Port", &values["port"]));
        fields.push(field("username", "Username", &values["username"]));
        fields.push(FormField {
            required: false,
            ..field("identity_file", "Private key file", &values["identity_file"])
        });
        fields.extend(ssh::tunnel::fields(&values)?);
        let sections = vec![ssh::tunnel::section(tunnel_open)];
        let answer = job
            .form_with("New SFTP connection", message.clone(), sections, fields, vec![Choice::new("save", "Save")])
            .await?;
        if answer.choice != "save" {
            return Err(Failure::new(code::CANCELLED, "Cancelled"));
        }
        values = ["name", "host", "port", "username", "identity_file"]
            .into_iter()
            .map(|key| (key.to_owned(), String::new()))
            .chain(answer.values.iter().map(|(key, value)| (key.clone(), value.trim().to_owned())))
            .collect();
        tunnel_open = false;
        let chosen = name.map_or_else(|| values["name"].clone(), str::to_owned);
        if name.is_none() {
            // The name asked for here: refused names ask again, with why.
            if let Err(error) = validate_name(&chosen) {
                message = format!("{}\n{note}", error.message);
                continue;
            }
            if load()?.contains_key(&chosen) {
                message = format!("A connection named “{chosen}” exists already.\n{note}");
                continue;
            }
        }
        let tunnel = match ssh::tunnel::entered(&values) {
            Ok(tunnel) => tunnel,
            Err(error) => {
                message = format!("{}\n{note}", error.message);
                tunnel_open = true;
                continue;
            }
        };
        let connection = Connection {
            host: values["host"].clone(),
            port: values["port"].parse().unwrap_or(0),
            username: values["username"].clone(),
            host_key: None,
            identity_file: Some(values["identity_file"].clone()).filter(|f| !f.is_empty()),
            agent: None,
            ssh: tunnel.as_ref().map(|(hop, _)| hop.name()),
        };
        match connection.validate() {
            Ok(()) => {
                if let Some((hop, key)) = &tunnel {
                    if !ssh::tunnel::save(hop, key.as_deref(), job).await? {
                        tunnel_open = true;
                        continue;
                    }
                }
                insert(&chosen, &connection)?;
                return Ok(chosen);
            }
            Err(error) => message = error.message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_order_then_the_rest_by_name() {
        let names = |v: &[&str]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(ordered(names(&["a", "b", "c", "d"]), &names(&["c", "gone", "a", "c"])), names(&["c", "a", "b", "d"]));
        assert_eq!(ordered(names(&["a", "b"]), &[]), names(&["a", "b"]), "no order: by name");
    }

    #[test]
    fn login_column_and_key_settings() {
        let connection = Connection {
            host: "h".into(),
            port: 22,
            username: "u".into(),
            ..Default::default()
        };
        assert_eq!(connection.login(), "Agent and keys");
        assert!(connection.uses_agent());
        let keys = Connection { agent: Some(false), ..connection.clone() };
        assert_eq!(keys.login(), "Keys");
        assert!(!keys.uses_agent());
        for (file, shown) in [
            ("~/.ssh/id_ed25519_work", "id_ed25519_work"),
            (r"C:\Keys\deploy.ppk", "deploy.ppk"),
            ("deploy", "deploy"),
        ] {
            let named = Connection { identity_file: Some(file.into()), ..connection.clone() };
            assert_eq!(named.login(), shown);
            assert!(named.validate().is_ok());
        }
        assert!(Connection { identity_file: Some(" ".into()), ..connection.clone() }.validate().is_err());
        assert!(Connection { identity_file: Some("a\nb".into()), ..connection.clone() }.validate().is_err());
        // Unset settings aren't written, so existing configurations stay as
        // they are; set ones round-trip.
        let text = toml::to_string(&connection).unwrap();
        assert!(!text.contains("identity_file") && !text.contains("agent"));
        let named = Connection { identity_file: Some("~/k".into()), agent: Some(false), ..connection };
        assert_eq!(toml::from_str::<Connection>(&toml::to_string(&named).unwrap()).unwrap(), named);
    }

    #[test]
    fn validates_connections_and_never_serializes_passwords() {
        let connection = Connection {
            host: "localhost".into(),
            port: 22,
            username: "user".into(),
            host_key: None,
            identity_file: None,
            agent: None,
            ssh: None,
        };
        assert!(connection.validate().is_ok());
        assert!(Connection {
            port: 0,
            ..connection.clone()
        }
        .validate()
        .is_err());
        assert!(Connection {
            host: "bad host".into(),
            ..connection.clone()
        }
        .validate()
        .is_err());
        assert!(validate_name("../escape").is_err());
        let text = toml::to_string(&connection).unwrap();
        assert!(!text.contains("password"));
        assert!(
            toml::from_str::<Connection>(&format!("{text}password = \"not allowed\"\n")).is_err()
        );
        assert_eq!(connection.credential_id(), "user@localhost:22");
    }

    #[test]
    #[ignore = "Uses this computer's real credential store; run explicitly with --ignored"]
    fn native_password_roundtrip_uses_the_os_credential_store() {
        let temporary = tempfile::tempdir().unwrap();
        let secret = Connection {
            host: "xcmd-credential-test.invalid".into(),
            port: 22,
            username: temporary.path().file_name().unwrap().to_string_lossy().into_owned(),
            ..Default::default()
        }
        .secret();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut job, _handle) = xcmd_plugin_kit::Job::detached(1);
            secret.set("temporary xcmd test password", &mut job).await.unwrap();
            let saved = secret.get(&mut job).await;
            // Before anything can fail, so that nothing is left behind.
            secret.forget().await.unwrap();
            assert_eq!(saved.unwrap().unwrap().as_str(), "temporary xcmd test password");
            assert!(secret.get(&mut job).await.unwrap().is_none());
        });
    }
}
