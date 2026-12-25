//! Saved connections' settings in the Properties window: the values of
//! those selected, and changes to them, for plugins whose connections are a
//! [`Settings`].

use std::future::Future;

use serde::{de::DeserializeOwned, Serialize};
use xcmd_protocol::props::{PropChange, PropItem, PropValue};
use xcmd_protocol::{code, Response};

use crate::connections::Store;
use crate::credentials::Secret;
use crate::{send, Failure, Job, Result};

/// The Properties tab of a connection's settings.
pub const CONNECTION: &str = "connection";

/// A saved connection that Properties shows and changes.
pub trait Settings: Clone + PartialEq + Serialize + DeserializeOwned {
    const STORE: Store;

    /// Its settings' values, by the keys the plugin declares.
    fn values(&self) -> Vec<(String, PropValue)>;

    /// The connection with these changes, checked.
    fn edit(&self, set: &[(String, PropChange)]) -> Result<Self>;

    /// Where its password is saved.
    fn secret(&self) -> Secret;

    /// Whether what is open must be closed for it to become `after`.
    fn reconnects(&self, _after: &Self) -> bool {
        true
    }

    /// Before it is saved: what else it needs saved.
    fn prepare(&self) -> Result<()> {
        Ok(())
    }
}

/// Answers `props` at the top level: the settings of connections `names`.
/// (Its `done` is the caller's to send.)
pub fn show<C: Settings>(id: u64, names: &[String]) -> Result<()> {
    let saved = C::STORE.load::<C>()?;
    let items: Vec<PropItem> = names.iter().filter_map(|n| saved.get(n).map(|c| PropItem { name: n.clone(), values: c.values() })).collect();
    if !items.is_empty() {
        send(Response::Props { id, items });
    }
    Ok(())
}

/// Does `set_props` at the top level: changes connections `names`, each
/// checked before any is saved. `forget` closes what is open of one. The
/// password of an account no connection has any more is forgotten.
pub async fn change<C: Settings, F: Future<Output = ()>>(id: u64, names: &[String], set: &[(String, PropChange)], job: &Job, forget: impl Fn(String) -> F) -> Result<()> {
    let mut saved = C::STORE.load::<C>()?;
    let mut edits = Vec::new();
    for name in names {
        let before = saved.remove(name).ok_or_else(|| Failure::new(code::NOT_FOUND, format!("Connection “{name}” not found")))?;
        let after = before.edit(set)?;
        edits.push((name, before, after));
    }
    for (name, before, after) in edits {
        job.check()?;
        if after != before {
            after.prepare()?;
            C::STORE.replace(name, &before, &after, "The connection changed meanwhile; open its properties again")?;
            if before.reconnects(&after) {
                forget(name.clone()).await;
            }
            let old = before.secret();
            if after.secret() != old && !C::STORE.load::<C>()?.values().any(|c| c.secret() == old) {
                old.forget().await?;
            }
        }
        send(Response::Props { id, items: vec![PropItem { name: name.clone(), values: after.values() }] });
        send(Response::Item { id, name: name.clone(), to: None });
    }
    Ok(())
}

fn invalid(message: String) -> Failure {
    Failure::new(code::INVALID_VALUE, message)
}

/// The text setting `key` is changed to, trimmed.
pub fn text(key: &str, change: &PropChange) -> Result<String> {
    match change {
        PropChange::Set(PropValue::Text(text)) => Ok(text.trim().to_owned()),
        _ => Err(invalid(format!("{key} must be text"))),
    }
}

/// Whether setting `key` is changed to on.
pub fn flag(key: &str, change: &PropChange) -> Result<bool> {
    match change {
        PropChange::Set(value) => value.as_bool(),
        _ => None,
    }
    .ok_or_else(|| invalid(format!("{key} must be on or off")))
}

/// Which of `choices` (their keys and what they mean) setting `key` is
/// changed to.
pub fn choice<T: Copy>(key: &str, change: &PropChange, choices: &[(&str, T)]) -> Result<T> {
    let chosen = text(key, change)?;
    choices.iter().find(|(k, _)| *k == chosen).map(|&(_, v)| v).ok_or_else(|| invalid(format!("{key} can't be “{chosen}”")))
}

/// For a key that is no setting.
pub fn unknown(key: &str) -> Failure {
    invalid(format!("{key} isn't a setting of a saved connection"))
}
