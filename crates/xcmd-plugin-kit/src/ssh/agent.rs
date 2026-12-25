//! Finding the user's SSH agent: `[plugin.sftp] agent_path`, then
//! `SSH_AUTH_SOCK`, then (on Windows) the OpenSSH agent's pipe and Pageant.
//! An agent that isn't there is not an error: logging in goes on with key
//! files.

use std::time::Duration;

use russh::keys::agent::client::{AgentClient, AgentStream};

use crate::Result;

pub type Agent = AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>;

/// How long finding and asking the agent may take before it counts as
/// not running.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// `[plugin.sftp] agent_path`: where the SSH agent is, when it isn't
/// where it usually is (a Unix socket, a Windows pipe, or `pageant`).
pub fn path() -> Result<Option<String>> {
    let config = xcmd_core::config::load()?;
    Ok(config
        .get("plugin")
        .and_then(|p| p.get("sftp"))
        .and_then(|s| s.get("agent_path"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned))
}

/// The first agent that answers, and what to call it in messages.
pub async fn connect(path: Option<String>) -> Option<(Agent, &'static str)> {
    tokio::time::timeout(TIMEOUT, find(path)).await.ok().flatten()
}

#[cfg(unix)]
async fn find(path: Option<String>) -> Option<(Agent, &'static str)> {
    let path = path
        .filter(|p| !p.eq_ignore_ascii_case("pageant"))
        .or_else(|| std::env::var("SSH_AUTH_SOCK").ok())
        .filter(|p| !p.is_empty())?;
    let agent = AgentClient::connect_uds(&path).await.ok()?;
    Some((agent.dynamic(), "SSH agent"))
}

#[cfg(windows)]
async fn find(path: Option<String>) -> Option<(Agent, &'static str)> {
    if let Some(path) = path {
        return if path.eq_ignore_ascii_case("pageant") {
            pageant().await
        } else {
            pipe(&path, "SSH agent").await
        };
    }
    if let Ok(path) = std::env::var("SSH_AUTH_SOCK") {
        let lower = path.replace('/', "\\").to_ascii_lowercase();
        if lower.starts_with(r"\\.\pipe\") {
            if let Some(agent) = pipe(&path, "SSH agent").await {
                return Some(agent);
            }
        }
    }
    if let Some(agent) = pipe(r"\\.\pipe\openssh-ssh-agent", "OpenSSH agent").await {
        return Some(agent);
    }
    pageant().await
}

#[cfg(windows)]
async fn pipe(path: &str, name: &'static str) -> Option<(Agent, &'static str)> {
    let agent = AgentClient::connect_named_pipe(path).await.ok()?;
    Some((agent.dynamic(), name))
}

#[cfg(windows)]
async fn pageant() -> Option<(Agent, &'static str)> {
    let agent = AgentClient::connect_pageant().await.ok()?;
    Some((agent.dynamic(), "Pageant"))
}

#[cfg(not(any(unix, windows)))]
async fn find(_: Option<String>) -> Option<(Agent, &'static str)> {
    None
}
