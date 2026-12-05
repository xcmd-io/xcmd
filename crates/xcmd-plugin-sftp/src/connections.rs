use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{code, Choice, Failure, FormField, Job, Result};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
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
        Ok(())
    }

    pub fn credential_id(&self) -> String {
        format!(
            "{}@{}:{}",
            self.username,
            self.host.to_lowercase(),
            self.port
        )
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
    {
        let connection = connection.clone();
        credential(move || forget_password(&connection)).await?;
    }
    xcmd_core::config::update(|config| {
        let connections = table(table(table(config, "plugin")?, "sftp")?, "connections")?;
        connections.remove(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Connection not found")
        })?;
        Ok(())
    })
    .map_err(config_error)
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
    ]);
    let note = "The password is requested when connecting, and saved only in the OS credential store.";
    let mut message = match name {
        Some(name) => format!("Connection: {name}\n{note}"),
        None => note.to_owned(),
    };
    loop {
        let mut fields = Vec::new();
        if name.is_none() {
            fields.push(field("name", "Name", &values["name"]));
        }
        fields.push(field("host", "Hostname", &values["host"]));
        fields.push(field("port", "Port", &values["port"]));
        fields.push(field("username", "Username", &values["username"]));
        let answer = job
            .form("New SFTP connection", message.clone(), fields, vec![Choice::new("save", "Save")])
            .await?;
        if answer.choice != "save" {
            return Err(Failure::new(code::CANCELLED, "Cancelled"));
        }
        values = ["name", "host", "port", "username"]
            .into_iter()
            .map(|key| (key.to_owned(), answer.values.get(key).cloned().unwrap_or_default().trim().to_owned()))
            .collect();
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
        let connection = Connection {
            host: values["host"].clone(),
            port: values["port"].parse().unwrap_or(0),
            username: values["username"].clone(),
            host_key: None,
        };
        match connection.validate() {
            Ok(()) => {
                insert(&chosen, &connection)?;
                return Ok(chosen);
            }
            Err(error) => message = error.message,
        }
    }
}

pub async fn ask_password(
    connection: &Connection,
    message: &str,
    job: &mut Job,
) -> Result<Zeroizing<String>> {
    let mut answer = job
        .form(
            "SFTP authentication",
            format!("{}\n{message}", connection.credential_id()),
            vec![FormField {
                key: "password".into(),
                label: "Password".into(),
                value: String::new(),
                secret: true,
                required: false,
            }],
            vec![Choice::new("connect", "Connect")],
        )
        .await?;
    if answer.choice != "connect" {
        return Err(Failure::new(code::CANCELLED, "Cancelled"));
    }
    let password = answer
        .values
        .remove("password")
        .ok_or_else(|| Failure::new(code::INVALID_NAME, "Password field is missing"))?;
    Ok(Zeroizing::new(password))
}

fn entry(connection: &Connection) -> Result<keyring::Entry> {
    keyring::Entry::new("xcmd.sftp", &connection.credential_id())
        .map_err(|error| credential_error("Cannot access the OS credential store", error))
}

fn credential_error(message: &str, error: keyring::Error) -> Failure {
    let message = message.to_owned();
    #[cfg(windows)]
    let message = match &error {
        keyring::Error::NoStorageAccess(source) | keyring::Error::PlatformFailure(source) => {
            match source.downcast_ref::<keyring::windows::Error>() {
                Some(error) => format!("{message} (Windows error {})", error.0),
                None => message,
            }
        }
        _ => message,
    };
    #[cfg(not(windows))]
    let _ = error;
    Failure::new("credentials", message)
}

async fn credential<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    // Secret Service's synchronous API must not run on a Tokio worker.
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| Failure::new("credentials", "OS credential store task failed"))?
}

pub async fn password(connection: &Connection) -> Result<Option<Zeroizing<String>>> {
    let connection = connection.clone();
    credential(move || match entry(&connection)?.get_password() {
        Ok(password) => Ok(Some(Zeroizing::new(password))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(credential_error(
            "Cannot read SFTP password from the OS credential store",
            error,
        )),
    })
    .await
}

pub async fn save_password(connection: &Connection, password: &str) -> Result<()> {
    let connection = connection.clone();
    let password = Zeroizing::new(password.to_owned());
    credential(move || {
        entry(&connection)?.set_password(&password).map_err(|error| {
            credential_error("Authentication succeeded, but the OS credential store could not save the password", error)
        })
    })
    .await
}

pub async fn save_password_or_confirm(
    connection: &Connection,
    password: &str,
    job: &mut Job,
) -> Result<()> {
    if let Err(error) = save_password(connection, password).await {
        let answer = job
            .form(
                "Password could not be saved",
                format!(
                    "{}\n{}\n\nContinue with the authenticated connection without saving the password? You may be asked for it again when reconnecting. No password will be written to a file.",
                    connection.credential_id(),
                    error.message,
                ),
                Vec::new(),
                vec![Choice::new("continue", "Continue without saving")],
            )
            .await?;
        if answer.choice != "continue" {
            return Err(Failure::new(code::CANCELLED, "Cancelled"));
        }
    }
    Ok(())
}

fn forget_password(connection: &Connection) -> Result<()> {
    match entry(connection)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(credential_error(
            "Cannot remove SFTP password from the OS credential store",
            error,
        )),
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
    fn validates_connections_and_never_serializes_passwords() {
        let connection = Connection {
            host: "localhost".into(),
            port: 22,
            username: "user".into(),
            host_key: None,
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

    #[cfg(windows)]
    #[test]
    #[ignore = "Requires working Windows Credential Manager access; run explicitly with --ignored"]
    fn native_password_roundtrip_uses_windows_credential_store() {
        let temporary = tempfile::tempdir().unwrap();
        let connection = Connection {
            host: "xcmd-credential-test.invalid".into(),
            port: 22,
            username: temporary
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            host_key: None,
        };
        struct Cleanup(keyring::Entry);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Err(error) = self.0.delete_credential() {
                    if !matches!(error, keyring::Error::NoEntry) {
                        eprintln!("xcmd-plugin-sftp: cannot remove temporary test credential");
                    }
                }
            }
        }
        let cleanup = Cleanup(entry(&connection).unwrap());
        cleanup
            .0
            .set_password("temporary xcmd test password")
            .expect("Windows Credential Manager is unavailable");
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            save_password(&connection, "temporary xcmd test password")
                .await
                .unwrap();
            let saved = password(&connection).await.unwrap().unwrap();
            assert_eq!(saved.as_str(), "temporary xcmd test password");
            forget_password(&connection).unwrap();
            assert!(password(&connection).await.unwrap().is_none());
        });
        drop(cleanup);
    }
}
