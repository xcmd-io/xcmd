//! Android devices: those the adb server sees, not saved connections.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::{self, Backend, ConnectError, CONNECTION};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::{code, item_icon, root_icon, ColumnDef, ColumnType, Kind, PluginInfo, PropChange, PropDecl, PropType, PropValue, Value};

use crate::adb;
use crate::session::Device;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub serial: String,
    pub model: String,
    /// `device`, `unauthorized`, `offline`…
    pub state: String,
}

pub struct Backend_;

pub const STORE: Store = Store { id: "adb", label: "Android" };

/// Where adb may be: on PATH, or in an Android SDK's platform-tools.
fn adb_candidates() -> Vec<std::path::PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut found = vec![std::path::PathBuf::from(exe)];
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(var) {
            found.push(std::path::Path::new(&sdk).join("platform-tools").join(exe));
        }
    }
    let home = std::env::var_os(if cfg!(windows) { "LOCALAPPDATA" } else { "HOME" }).map(std::path::PathBuf::from);
    if let Some(home) = home {
        let sdk = if cfg!(windows) { home.join("Android").join("Sdk") } else if cfg!(target_os = "macos") { home.join("Library").join("Android").join("sdk") } else { home.join("Android").join("Sdk") };
        found.push(sdk.join("platform-tools").join(exe));
    }
    found
}

/// The devices list, starting the adb server if it isn't running.
async fn devices() -> Result<Vec<adb::Device>> {
    let address = adb::server_address();
    match adb::host(&address, "host:devices-l").await {
        Ok(text) => return Ok(adb::devices(&text)),
        Err(error) if error.kind() != std::io::ErrorKind::ConnectionRefused => {
            return Err(Failure::new("io", format!("The adb server at {address} doesn't answer: {error}")));
        }
        Err(_) => {}
    }
    for adb in adb_candidates() {
        let started = tokio::process::Command::new(&adb).arg("start-server").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(20), started).await {
            if status.success() {
                let text = adb::host(&address, "host:devices-l").await.map_err(|e| Failure::new("io", format!("adb started, but doesn't answer: {e}")))?;
                return Ok(adb::devices(&text));
            }
        }
    }
    Err(Failure::new(code::NOT_FOUND, "adb isn't running and can't be found: install Android's platform tools (adb) and put them on PATH, or set ANDROID_HOME"))
}

impl Backend for Backend_ {
    type Config = Config;
    type Session = Device;
    const STORE: Store = STORE;

    fn program(&self) -> &'static str {
        "xcmd-plugin-adb"
    }

    fn info(&self) -> PluginInfo {
        let info = server::info(
            "Android",
            "adb",
            vec![
                ColumnDef { width: Some(160.0), ..ColumnDef::new("model", "Model", ColumnType::Text) },
                ColumnDef { width: Some(96.0), ..ColumnDef::new("state", "State", ColumnType::Text) },
            ],
            vec![
                PropDecl::new("model", "Model", PropType::Text, CONNECTION).only(Kind::Dir),
                PropDecl::new("state", "State", PropType::Text, CONNECTION).only(Kind::Dir),
            ],
            true,
        );
        let mut ops = info.ops.clone();
        ops.push(xcmd_protocol::op::SHELL.into());
        PluginInfo { root_icon: Some(root_icon::PHONE.into()), root_item_icon: Some(item_icon::PHONE.into()), ops, ..info }
    }

    /// One terminal per device.
    fn shell_key(&self, name: &str) -> Option<String> {
        Some(name.to_owned())
    }

    async fn shell(&self, _name: &str, c: &Config, remote: &str, cols: u16, rows: u16, job: Job) -> Result<()> {
        if c.state != "device" {
            return Err(Failure::new("offline", "The device isn't connected"));
        }
        crate::terminal::run(&adb::server_address(), &c.serial, remote, cols, rows, job).await
    }

    async fn ask_new(&self, _: Option<&str>, _: &mut Job) -> Result<(String, Config)> {
        Err(Failure::new(code::UNSUPPORTED, "Android devices are found when they are connected"))
    }

    async fn discover(&self) -> Result<Option<server::Found<Config>>> {
        Ok(Some(devices().await?.into_iter().map(|d| (d.serial.clone(), Config { serial: d.serial, model: d.model, state: d.state })).collect()))
    }

    fn root_values(&self, c: &Config) -> Vec<Value> {
        let state = match c.state.as_str() {
            "device" => "Connected",
            "unauthorized" => "Not allowed yet",
            "offline" => "Offline",
            other => other,
        };
        vec![Value::Text(c.model.clone()), Value::Text(state.into())]
    }

    fn props(&self, c: &Config) -> Vec<(String, PropValue)> {
        vec![("model".into(), PropValue::Text(c.model.clone())), ("state".into(), PropValue::Text(c.state.clone()))]
    }

    fn edit(&self, _: &Config, _: &[(String, PropChange)]) -> Result<Config> {
        Err(Failure::new(code::UNSUPPORTED, "A device's settings aren't changed here"))
    }

    fn secret(&self, _: &Config) -> Option<Secret> {
        None
    }

    async fn connect(&self, c: &Config, _: Option<&str>) -> std::result::Result<Device, ConnectError> {
        match c.state.as_str() {
            "device" => {}
            "unauthorized" => return Err(Failure::new(code::ACCESS_DENIED, "Allow USB debugging on the device: unlock it and accept this computer").into()),
            other => return Err(Failure::new("offline", format!("The device is {other}: reconnect it, or restart adb")).into()),
        }
        let address = adb::server_address();
        let features = adb::host(&address, &format!("host-serial:{}:features", c.serial)).await.unwrap_or_default();
        let v2 = features.split(',').any(|f| f == "stat_v2") && features.split(',').any(|f| f == "ls_v2");
        Ok(Device::new(address, c.serial.clone(), v2))
    }

    fn trust(&self, c: &Config, _: &str) -> Config {
        c.clone()
    }
}
