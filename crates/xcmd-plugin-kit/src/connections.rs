//! A plugin's saved connections: `[plugin.<id>.connections.<name>]` in
//! `xcmd.toml`, in the user's order (`[plugin.<id>] order`, set with
//! Alt+↑ / Alt+↓ in xcmd).

use std::collections::BTreeMap;
use std::io;

use serde::{de::DeserializeOwned, Serialize};
use xcmd_protocol::code;

use crate::{Failure, Result};

/// The saved connections of plugin `id` (`label` names it in messages).
#[derive(Clone, Copy, Debug)]
pub struct Store {
    pub id: &'static str,
    pub label: &'static str,
}

impl Store {
    /// The plugin's own table, `[plugin.<id>]`, if there is one.
    pub fn settings(&self) -> Result<Option<toml::Table>> {
        let config = xcmd_core::config::load()?;
        let Some(plugin) = config.get("plugin") else { return Ok(None) };
        let plugin = plugin.as_table().ok_or_else(|| Failure::new("configuration", "Expected a plugin configuration table"))?;
        match plugin.get(self.id) {
            None => Ok(None),
            Some(toml::Value::Table(t)) => Ok(Some(t.clone())),
            Some(_) => Err(Failure::new("configuration", format!("Expected an {} configuration table", self.label))),
        }
    }

    /// One setting of `[plugin.<id>]`, if set.
    pub fn setting(&self, key: &str) -> Result<Option<toml::Value>> {
        Ok(self.settings()?.and_then(|mut t| t.remove(key)))
    }

    /// Every saved connection, by name, as `C`. Names are checked; the
    /// connections themselves are the caller's to check.
    pub fn load<C: DeserializeOwned>(&self) -> Result<BTreeMap<String, C>> {
        let Some(connections) = self.setting("connections")? else { return Ok(BTreeMap::new()) };
        let connections: BTreeMap<String, C> = connections
            .try_into()
            .map_err(|_| Failure::new("configuration", format!("Invalid {} connection configuration", self.label)))?;
        for name in connections.keys() {
            validate_name(name)?;
        }
        Ok(connections)
    }

    /// The names of `connections` in the user's order, then those it
    /// doesn't list, by name.
    pub fn in_order<C>(&self, connections: &BTreeMap<String, C>) -> Result<Vec<String>> {
        let order: Vec<String> = self
            .setting("order")?
            .and_then(|v| v.as_array().cloned())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        Ok(ordered(connections.keys().cloned().collect(), &order))
    }

    /// Keeps the connections in the order `names` (all of them, each once).
    pub fn reorder<C: DeserializeOwned>(&self, names: &[String]) -> Result<()> {
        let existing = self.load::<C>()?;
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        if names.len() != existing.len() || unique.len() != names.len() || names.iter().any(|n| !existing.contains_key(n)) {
            return Err(Failure::new(code::INVALID_PATH, "The connections changed meanwhile; read the list again"));
        }
        self.update(|plugin| {
            let order = names.iter().map(|n| toml::Value::String(n.clone())).collect();
            plugin.insert("order".into(), toml::Value::Array(order));
            Ok(())
        })
    }

    /// Saves a new connection; `exists` if the name is taken.
    pub fn insert<C: Serialize>(&self, name: &str, connection: &C) -> Result<()> {
        validate_name(name)?;
        let value = toml::Value::try_from(connection).map_err(|_| Failure::new("configuration", "Cannot save the connection"))?;
        self.update(|plugin| {
            let connections = table(plugin, "connections")?;
            if connections.contains_key(name) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Connection name already exists"));
            }
            connections.insert(name.to_owned(), value);
            Ok(())
        })
    }

    /// Replaces connection `name`, if it is still `before` (else nothing is
    /// written and `changed` is the error).
    pub fn replace<C: Serialize + DeserializeOwned + PartialEq>(&self, name: &str, before: &C, after: &C, changed: &str) -> Result<()> {
        let value = toml::Value::try_from(after).map_err(|_| Failure::new("configuration", "Cannot save the connection"))?;
        let label = self.label;
        self.update(|plugin| {
            let connections = table(plugin, "connections")?;
            let current = connections.get_mut(name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Connection was removed"))?;
            let now: C = current.clone().try_into().map_err(|_| io::Error::other(format!("Invalid {label} connection configuration")))?;
            if now != *before {
                return Err(io::Error::other(changed.to_owned()));
            }
            *current = value;
            Ok(())
        })
    }

    /// Renames connection `name` to `to`; its place in the order goes with it.
    pub fn rename(&self, name: &str, to: &str) -> Result<()> {
        validate_name(to)?;
        self.update(|plugin| {
            if let Some(toml::Value::Array(order)) = plugin.get_mut("order") {
                for v in order.iter_mut().filter(|v| v.as_str() == Some(name)) {
                    *v = toml::Value::String(to.to_owned());
                }
            }
            let connections = table(plugin, "connections")?;
            if connections.contains_key(to) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Connection name already exists"));
            }
            let value = connections.remove(name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Connection not found"))?;
            connections.insert(to.to_owned(), value);
            Ok(())
        })
    }

    /// Forgets connection `name` (not its password: see [`crate::credentials`]).
    pub fn remove(&self, name: &str) -> Result<()> {
        self.update(|plugin| {
            table(plugin, "connections")?
                .remove(name)
                .map(|_| ())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Connection not found"))
        })
    }

    /// Changes `[plugin.<id>]`.
    fn update(&self, change: impl FnOnce(&mut toml::Table) -> io::Result<()>) -> Result<()> {
        xcmd_core::config::update(|config| change(table(table(config, "plugin")?, self.id)?)).map_err(config_error)
    }
}

fn table<'a>(parent: &'a mut toml::Table, key: &str) -> io::Result<&'a mut toml::Table> {
    parent
        .entry(key.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::other(format!("Invalid configuration table {key}")))
}

fn config_error(error: io::Error) -> Failure {
    let code = match error.kind() {
        io::ErrorKind::AlreadyExists => code::EXISTS,
        io::ErrorKind::NotFound => code::NOT_FOUND,
        _ => "configuration",
    };
    Failure::new(code, error.to_string())
}

/// `names` (by name) in `order`: those it lists first, as it lists them
/// (once each), then the rest. Names it lists that are gone are left out.
pub fn ordered(names: Vec<String>, order: &[String]) -> Vec<String> {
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

/// A connection's name: also the first part of its paths.
pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.chars().any(char::is_control) {
        Err(Failure::new(code::INVALID_NAME, "Connection names must be nonempty and cannot contain / or control characters"))
    } else {
        Ok(())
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
    fn connection_names() {
        assert!(validate_name("prod").is_ok());
        for bad in ["", ".", "..", "a/b", "a\nb"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }
}
