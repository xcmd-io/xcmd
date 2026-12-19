//! Release checks and staged, user-approved replacement.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use sha2::{Digest, Sha256};
use xcmd_protocol::json::{self, Json};

const INTERVAL: u64 = 24 * 60 * 60;
const MAX_METADATA: u64 = 2 * 1024 * 1024;
const MAX_PACKAGE: u64 = 600 * 1024 * 1024;
const MAX_BINARY: u64 = 500 * 1024 * 1024;
/// The plugins shipped next to xcmd, as CI packages them (ci.yml's
/// Package step): an update installs each, also one new to an
/// installation.
const PLUGINS: [&str; 10] = [
    "xcmd-plugin-local",
    "xcmd-plugin-zip",
    "xcmd-plugin-s3",
    "xcmd-plugin-sftp",
    "xcmd-plugin-mssql",
    "xcmd-plugin-tar",
    "xcmd-plugin-gz",
    "xcmd-plugin-xz",
    "xcmd-plugin-7z",
    "xcmd-plugin-rar",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Release,
    Prerelease,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Release => "Release",
            Self::Prerelease => "Prerelease",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Prerelease => "prerelease",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "release" => Some(Self::Release),
            "prerelease" => Some(Self::Prerelease),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct Release {
    channel: Channel,
    name: String,
    digest: String,
    url: String,
}

fn target() -> Result<&'static str, String> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Ok("x86_64-pc-windows-msvc.zip")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok("x86_64-unknown-linux-gnu.tar.gz")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Ok("aarch64-apple-darwin.tar.gz")
    } else {
        Err("No release is available for this platform".into())
    }
}

fn binary(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn parse_release(text: &str, channel: Channel) -> Result<Release, String> {
    let json = json::parse(text).map_err(|e| format!("Invalid release metadata: {e}"))?;
    if json.get("draft").and_then(Json::as_bool) != Some(false)
        || json.get("prerelease").and_then(Json::as_bool) != Some(channel == Channel::Prerelease)
    {
        return Err("The release does not match the selected channel".into());
    }
    let suffix = format!("-{}", target()?);
    let assets = json
        .get("assets")
        .and_then(Json::as_array)
        .ok_or("Release has no assets")?;
    let mut matching = assets.iter().filter(|asset| {
        asset
            .get("name")
            .and_then(Json::as_str)
            .is_some_and(|n| n.starts_with("xcmd-") && n.ends_with(&suffix))
    });
    let asset = matching
        .next()
        .ok_or("No package is available for this platform")?;
    if matching.next().is_some() {
        return Err("Release has multiple packages for this platform".into());
    }
    let name = asset
        .get("name")
        .and_then(Json::as_str)
        .ok_or("Missing package name")?;
    if !name
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
    {
        return Err("Invalid package name".into());
    }
    let digest = asset
        .get("digest")
        .and_then(Json::as_str)
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| {
            d.len() == 64
                && d.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
        .ok_or("Missing or invalid package SHA-256 digest")?;
    let url = asset
        .get("browser_download_url")
        .and_then(Json::as_str)
        .ok_or("Missing package URL")?;
    if !url.starts_with("https://github.com/xcmd-io/xcmd/releases/download/")
        || !url.ends_with(&format!("/{name}"))
    {
        return Err("Invalid package URL".into());
    }
    Ok(Release {
        channel,
        name: name.into(),
        digest: digest.into(),
        url: url.into(),
    })
}

fn request(url: &str) -> Result<ureq::Response, String> {
    ureq::AgentBuilder::new()
        .https_only(true)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .timeout_write(Duration::from_secs(60))
        .build()
        .get(url)
        .set("User-Agent", "xcmd-updater")
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            // Said without the address: what went wrong, not where.
            ureq::Error::Status(NOT_FOUND, _) => NO_RELEASES.to_owned(),
            ureq::Error::Status(code, _) => format!("GitHub answered with error {code}"),
            ureq::Error::Transport(t) => format!("couldn't reach GitHub ({})", t.kind()),
        })
}

const NOT_FOUND: u16 = 404;

/// What a check says when the channel has nothing published yet (no
/// release made, only prereleases): not a failure.
pub const NO_RELEASES: &str = "Nothing has been published on this channel yet";

/// What a download says when the release it was checked against has since
/// been replaced on GitHub: the cached release is stale.
const GONE: &str = "The update's file is no longer on GitHub";

fn check(channel: Channel) -> Result<Release, String> {
    let endpoint = match channel {
        Channel::Release => "https://api.github.com/repos/xcmd-io/xcmd/releases/latest",
        Channel::Prerelease => "https://api.github.com/repos/xcmd-io/xcmd/releases/tags/prerelease",
    };
    let mut text = String::new();
    request(endpoint)?
        .into_reader()
        .take(MAX_METADATA + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_METADATA {
        return Err("Release metadata is too large".into());
    }
    parse_release(&text, channel)
}

fn hash_file(path: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut file = File::open(path)?;
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check_wait(checked: u64, current: u64) -> u64 {
    INTERVAL.saturating_sub(current.saturating_sub(checked))
}

fn asset_version(name: &str) -> Option<&str> {
    name.strip_prefix("xcmd-")?
        .strip_suffix(&format!("-{}", target().ok()?))
}

fn semver(version: &str) -> Option<semver::Version> {
    let (main, suffix) = version
        .split_once(['-', '+'])
        .map_or((version, ""), |(a, _)| (a, &version[a.len()..]));
    let dots = main.bytes().filter(|b| *b == b'.').count();
    if dots > 2 {
        return None;
    }
    semver::Version::parse(&format!("{main}{}{suffix}", ".0".repeat(2 - dots))).ok()
}

fn newer(
    release: &Release,
    installed_channel: Option<Channel>,
    installed_version: Option<&str>,
) -> bool {
    if installed_channel != Some(release.channel) {
        return true;
    }
    let (Some(remote), Some(local)) = (asset_version(&release.name), installed_version) else {
        return true;
    };
    if release.channel == Channel::Prerelease {
        remote > local
    } else {
        match (semver(remote), semver(local)) {
            (Some(remote), Some(local)) => remote > local,
            _ => remote != local,
        }
    }
}

fn installed(exe: &Path) -> (Option<Channel>, Option<String>) {
    if let Some(dir) = exe.parent() {
        if let Ok(marker) = fs::read_to_string(dir.join(".xcmd-release")) {
            let mut lines = marker.lines();
            let channel = lines.next().and_then(Channel::parse);
            let asset = lines.next().and_then(asset_version).map(str::to_owned);
            let prefix = format!("{} sha256:", binary("xcmd"));
            let main_hash = lines.find_map(|line| line.strip_prefix(&prefix));
            if main_hash
                .is_some_and(|expected| hash_file(exe).is_ok_and(|actual| actual == expected))
            {
                return (channel, asset);
            }
        }
    }
    (
        option_env!("XCMD_BUILD_CHANNEL").and_then(Channel::parse),
        option_env!("XCMD_BUILD_VERSION").map(str::to_owned),
    )
}

fn marker_channel(exe: &Path) -> Option<Channel> {
    let marker = fs::read_to_string(exe.parent()?.join(".xcmd-release")).ok()?;
    marker.lines().next().and_then(Channel::parse)
}

fn config_key(exe: &Path) -> String {
    format!("{:x}", Sha256::digest(exe.as_os_str().as_encoded_bytes()))
}

fn config_read(exe: &Path) -> Result<toml::Table, String> {
    let root =
        xcmd_core::config::load().map_err(|e| format!("Cannot load update settings: {e}"))?;
    let Some(updates) = root.get("updates") else {
        return Ok(toml::Table::new());
    };
    let updates = updates.as_table().ok_or("Invalid updates settings")?;
    let Some(installation) = updates.get(&config_key(exe)) else {
        return Ok(toml::Table::new());
    };
    installation
        .as_table()
        .cloned()
        .ok_or_else(|| "Invalid installation update settings".into())
}

fn config_write(exe: &Path, values: &toml::Table, expected: Option<Channel>) -> Result<(), String> {
    xcmd_core::config::update(|root| {
        let updates = root
            .entry("updates")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid updates settings")
            })?;
        let key = config_key(exe);
        if let Some(expected) = expected {
            if let Some(channel) = updates
                .get(&key)
                .and_then(toml::Value::as_table)
                .and_then(|v| v.get("channel"))
                .and_then(toml::Value::as_str)
                .and_then(Channel::parse)
            {
                if channel != expected {
                    return Err(io::Error::other(
                        "update channel changed in another instance; restart xcmd to refresh",
                    ));
                }
            }
        }
        let mut values = values.clone();
        values.insert("exe".into(), exe.to_string_lossy().into_owned().into());
        updates.insert(key.clone(), toml::Value::Table(values));
        prune(updates, &key, now());
        Ok(())
    })
    .map_err(|e| format!("Cannot save update settings: {e}"))
}

/// How long an installation's update settings are kept after its
/// executable is gone and it stopped checking.
const KEEP_GONE: u64 = 30 * INTERVAL;

/// Drops the update settings of other installations (`keep` is this one's
/// key) whose executable is gone and which haven't checked for
/// [`KEEP_GONE`]. An entry from before `exe` was saved counts as gone, so
/// it goes once it hasn't checked for that long. A missing executable alone
/// isn't enough: it may be on a drive that isn't connected right now.
fn prune(updates: &mut toml::Table, keep: &str, now: u64) {
    updates.retain(|key, value| {
        if key == keep {
            return true;
        }
        let Some(entry) = value.as_table() else { return false };
        let exists = entry.get("exe").and_then(toml::Value::as_str).is_some_and(|exe| Path::new(exe).exists());
        let checked = entry.get("checked").and_then(toml::Value::as_integer).and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
        exists || now.saturating_sub(checked) < KEEP_GONE
    });
}

enum Event {
    Checked(Channel, Result<String, String>),
    /// A download finished, failed or stopped; by its [`Download::id`].
    Downloaded(u64, Result<Prepared, String>),
}

/// Shared between the UI and the thread that downloads and verifies.
#[derive(Default)]
struct Progress {
    cancel: AtomicBool,
    received: AtomicU64,
    /// From `Content-Length`; 0 when the server does not say.
    total: AtomicU64,
    /// Downloaded; now unpacking and checking the files.
    verifying: AtomicBool,
}

/// The download in progress.
struct Download {
    /// Tells its `Downloaded` event from that of a download cancelled earlier.
    id: u64,
    name: String,
    started: Instant,
    progress: Arc<Progress>,
}

/// A running download, as the background tasks list shows it.
pub struct DownloadTask {
    /// The release's file name.
    pub name: String,
    pub received: u64,
    pub total: Option<u64>,
    pub verifying: bool,
    pub started: Instant,
}

const CANCELLED: &str = "Cancelled";

pub struct Updater {
    exe: PathBuf,
    exe_hash: String,
    config: toml::Table,
    pub channel: Channel,
    pub status: String,
    pub busy: bool,
    pub conflicts: Vec<String>,
    pub replace_unknown: bool,
    /// Why the last download or install failed (the status bar's button
    /// says so); cleared when one starts again.
    pub failure: Option<String>,
    /// The update was handed to the helper: xcmd is closing to be updated.
    pub installing: bool,
    release: Option<Release>,
    prepared: Option<Prepared>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    enabled: bool,
    helper_stdin: Option<std::process::ChildStdin>,
    download: Option<Download>,
    downloads: u64,
}

impl Updater {
    pub fn disabled() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            exe: PathBuf::new(),
            exe_hash: String::new(),
            config: toml::Table::new(),
            channel: Channel::Prerelease,
            status: String::new(),
            busy: false,
            conflicts: Vec::new(),
            replace_unknown: false,
            failure: None,
            installing: false,
            release: None,
            prepared: None,
            tx,
            rx,
            enabled: false,
            helper_stdin: None,
            download: None,
            downloads: 0,
        }
    }

    pub fn new() -> Self {
        let mut u = Self::disabled();
        u.enabled = true;
        match std::env::current_exe() {
            Ok(exe) => {
                u.exe = exe;
                match file_state(&u.exe) {
                    Ok(hash) => u.exe_hash = hash,
                    Err(error) => {
                        u.status = error;
                        u.enabled = false;
                        return u;
                    }
                }
                match config_read(&u.exe) {
                    Ok(config) => u.config = config,
                    Err(error) => {
                        u.status = error;
                        u.enabled = false;
                        return u;
                    }
                }
                u.channel = if let Some(value) = u.config.get("channel") {
                    match value.as_str().and_then(Channel::parse) {
                        Some(channel) => channel,
                        None => {
                            u.status = "Invalid update channel in settings".into();
                            u.enabled = false;
                            return u;
                        }
                    }
                } else {
                    marker_channel(&u.exe)
                        .or_else(|| option_env!("XCMD_BUILD_CHANNEL").and_then(Channel::parse))
                        .unwrap_or(Channel::Prerelease)
                };
                u.config.insert("channel".into(), u.channel.key().into());
                if let Some(text) = u.config.get("release").and_then(toml::Value::as_str) {
                    match parse_release(text, u.channel) {
                        Ok(release) => u.accept(release),
                        Err(error) => u.status = format!("Cannot read cached update: {error}"),
                    }
                }
            }
            Err(error) => {
                u.enabled = false;
                u.status = format!("Cannot locate xcmd: {error}");
            }
        }
        u
    }

    fn accept(&mut self, release: Release) {
        let (channel, version) = installed(&self.exe);
        if newer(&release, channel, version.as_deref()) {
            let staged = self.prepared.as_ref().is_some_and(|p| {
                p.release.name == release.name
                    && p.release.digest == release.digest
                    && p.release.channel == release.channel
            });
            if staged {
                self.status = "Update downloaded and verified. Restart when ready.".into();
            } else {
                self.prepared = None;
                self.conflicts.clear();
                self.replace_unknown = false;
                self.status = format!("Update available: {}", release.name);
            }
            self.release = Some(release);
        } else {
            self.prepared = None;
            self.conflicts.clear();
            self.replace_unknown = false;
            self.status = "xcmd is up to date on this channel".into();
            self.release = None;
        }
    }

    /// The cached release's file was replaced by a newer build: forget it
    /// so `poll` checks again at once (the check saves what it finds),
    /// rather than retrying a file that will never come back.
    fn forget_release(&mut self) {
        self.release = None;
        self.failure = None;
        self.config.remove("release");
        self.config.remove("checked");
        self.status = "The update was replaced by a newer one; checking again…".into();
    }

    pub fn available(&self) -> bool {
        self.release.is_some()
    }

    /// It can check for updates here (else `status` says why not).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Checking, with no download running.
    pub fn checking(&self) -> bool {
        self.busy && self.download.is_none()
    }

    /// The version of the update available, from its file's name
    /// (`xcmd-<version>-<target>.zip`), else that name.
    pub fn release_version(&self) -> Option<String> {
        let name = &self.release.as_ref()?.name;
        let rest = name.strip_prefix("xcmd-").unwrap_or(name);
        let version = match target() {
            Ok(target) => rest.split(&format!("-{target}")).next().unwrap_or(rest),
            Err(_) => rest,
        };
        Some(version.to_owned())
    }

    /// When it last checked, in seconds since 1970.
    pub fn last_checked(&self) -> Option<u64> {
        self.config.get("checked").and_then(toml::Value::as_integer).and_then(|n| u64::try_from(n).ok()).filter(|&n| n > 0)
    }

    /// The channel's name as the settings show it.
    pub fn channel_label(&self) -> &'static str {
        self.channel.label()
    }
    pub fn downloaded(&self) -> bool {
        self.prepared.is_some()
    }

    pub fn select(&mut self, channel: Channel, ctx: &egui::Context) {
        if self.busy || channel == self.channel {
            return;
        }
        let mut config = self.config.clone();
        config.insert("channel".into(), channel.key().into());
        config.remove("release");
        config.remove("checked");
        if let Err(error) = config_write(&self.exe, &config, None) {
            self.status = error;
            return;
        }
        self.config = config;
        self.channel = channel;
        self.release = None;
        self.prepared = None;
        self.conflicts.clear();
        self.replace_unknown = false;
        self.start_check(ctx);
    }

    pub fn start_check(&mut self, ctx: &egui::Context) {
        if !self.enabled || self.busy {
            return;
        }
        self.busy = true;
        self.status = "Checking for updates…".into();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let channel = self.channel;
        std::thread::spawn(move || {
            let result = check(channel).map(|release| {
                let mut object = String::new();
                // Cache only the verified fields in a release-shaped JSON object.
                let asset = Json::Obj(vec![
                    ("name".into(), Json::Str(release.name)),
                    (
                        "digest".into(),
                        Json::Str(format!("sha256:{}", release.digest)),
                    ),
                    ("browser_download_url".into(), Json::Str(release.url)),
                ]);
                Json::Obj(vec![
                    ("draft".into(), Json::Bool(false)),
                    (
                        "prerelease".into(),
                        Json::Bool(channel == Channel::Prerelease),
                    ),
                    ("assets".into(), Json::Arr(vec![asset])),
                ])
                .write_to(&mut object);
                object
            });
            let _ = tx.send(Event::Checked(channel, result));
            ctx.request_repaint();
        });
    }

    pub fn download(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let Some(release) = self.release.clone() else {
            return;
        };
        let (id, progress) = self.begin_download(release.name.clone());
        let exe = self.exe.clone();
        let exe_hash = self.exe_hash.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = prepare(&exe, &exe_hash, release, &progress);
            let _ = tx.send(Event::Downloaded(id, result));
            ctx.request_repaint();
        });
    }

    fn begin_download(&mut self, name: String) -> (u64, Arc<Progress>) {
        self.downloads += 1;
        let progress = Arc::new(Progress::default());
        self.download =
            Some(Download { id: self.downloads, name, started: Instant::now(), progress: progress.clone() });
        self.busy = true;
        self.failure = None;
        self.status = "Downloading and verifying the update…".into();
        (self.downloads, progress)
    }

    /// The download in progress, if any.
    pub fn download_task(&self) -> Option<DownloadTask> {
        let d = self.download.as_ref()?;
        let total = d.progress.total.load(Ordering::Relaxed);
        Some(DownloadTask {
            name: d.name.clone(),
            received: d.progress.received.load(Ordering::Relaxed),
            total: (total > 0).then_some(total),
            verifying: d.progress.verifying.load(Ordering::Relaxed),
            started: d.started,
        })
    }

    /// Stops the download in progress. The UI is free at once; the thread
    /// stops at its next read (at most the read timeout on a stalled
    /// connection), deletes what it staged, and its result is ignored.
    pub fn cancel_download(&mut self) -> bool {
        let Some(d) = self.download.take() else { return false };
        d.progress.cancel.store(true, Ordering::Release);
        self.busy = false;
        self.status = match &self.release {
            Some(release) => format!("Update download cancelled. Update available: {}", release.name),
            None => "Update download cancelled".into(),
        };
        true
    }

    pub fn poll(&mut self, ctx: &egui::Context, auto_restart: bool) {
        if !self.enabled {
            return;
        }
        let mut downloaded = false;
        while let Ok(event) = self.rx.try_recv() {
            if let Event::Downloaded(id, _) = &event {
                // A download cancelled earlier: the UI already moved on.
                if self.download.as_ref().map(|d| d.id) != Some(*id) {
                    continue;
                }
                self.download = None;
            }
            self.busy = false;
            match event {
                Event::Checked(channel, result) if channel == self.channel => {
                    self.config.insert("checked".into(), (now() as i64).into());
                    match result {
                        Ok(text) => {
                            self.config.insert("release".into(), text.clone().into());
                            match parse_release(&text, channel) {
                                Ok(release) => self.accept(release),
                                Err(e) => self.status = e,
                            }
                        }
                        Err(error) if error == NO_RELEASES => {
                            self.release = None;
                            self.status = format!("{NO_RELEASES}.");
                        }
                        Err(error) => self.status = format!("Update check failed: {error}"),
                    }
                    if let Err(error) = config_write(&self.exe, &self.config, Some(channel)) {
                        self.status = error;
                    }
                }
                Event::Checked(_, _) => {}
                Event::Downloaded(_, Ok(prepared)) => {
                    self.conflicts = prepared.conflicts.clone();
                    self.status = "Update downloaded and verified. Restart when ready.".into();
                    self.prepared = Some(prepared);
                    downloaded = true;
                }
                Event::Downloaded(_, Err(error)) if error == GONE => self.forget_release(),
                Event::Downloaded(_, Err(error)) => {
                    self.status = format!("Update download failed: {error}");
                    self.failure = Some(self.status.clone());
                }
            }
        }
        if downloaded && auto_restart {
            self.restart_and_close(ctx);
        }
        let checked = self
            .config
            .get("checked")
            .and_then(toml::Value::as_integer)
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(0);
        let wait = check_wait(checked, now());
        if wait == 0 && !self.busy {
            self.start_check(ctx);
        } else if wait > 0 {
            ctx.request_repaint_after(Duration::from_secs(wait));
        }
    }

    pub fn restart_and_close(&mut self, ctx: &egui::Context) {
        match self.restart() {
            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(error) => {
                self.status = format!("Cannot install update: {error}");
                self.failure = Some(self.status.clone());
            }
        }
    }

    pub fn restart(&mut self) -> Result<(), String> {
        self.install(true)
    }

    /// xcmd is closing with an update downloaded: it is installed once xcmd
    /// has exited, without starting it again; the next start says how it
    /// went (see [`take_quiet_result`]). Nothing if none is downloaded.
    pub fn install_on_exit(&mut self) {
        if self.prepared.is_none() {
            return;
        }
        if let Err(error) = self.install(false) {
            eprintln!("xcmd: cannot install the update on exit: {error}");
        }
    }

    /// Hands the downloaded update to the helper, which installs it once xcmd
    /// has exited, and starts xcmd again if `relaunch`.
    fn install(&mut self, relaunch: bool) -> Result<(), String> {
        let prepared = self
            .prepared
            .as_ref()
            .ok_or("No update has been downloaded")?;
        let mut files = vec![("xcmd".to_owned(), self.exe.clone())];
        for plugin in PLUGINS {
            let name = binary(plugin);
            if self.replace_unknown || !prepared.conflicts.contains(&name) {
                files.push((
                    name.clone(),
                    self.exe
                        .parent()
                        .ok_or("Invalid executable path")?
                        .join(name),
                ));
            }
        }
        let mut entries = Vec::new();
        for (source, destination) in files {
            let expected = file_state(&destination)?;
            if prepared.before.get(&source) != Some(&expected) {
                return Err(format!(
                    "{} changed after the download; check and download again",
                    destination.display()
                ));
            }
            let staged = prepared.dir.path().join(&source);
            let staged_hash = hash_file(&staged).map_err(|e| e.to_string())?;
            if prepared.after.get(&source) != Some(&staged_hash) {
                return Err(format!("Staged file changed: {}", staged.display()));
            }
            entries.push(toml::Value::Table(toml::Table::from_iter([
                ("source".into(), source.into()),
                ("before".into(), expected.into()),
                ("after".into(), staged_hash.into()),
            ])));
        }
        let marker = self
            .exe
            .parent()
            .ok_or("Invalid executable path")?
            .join(".xcmd-release");
        let mut text = format!(
            "{}\n{}\n",
            prepared.release.channel.key(),
            prepared.release.name
        );
        for entry in &entries {
            let item = entry.as_table().ok_or("Invalid update entry")?;
            let source = item["source"].as_str().ok_or("Invalid update source")?;
            let hash = item["after"].as_str().ok_or("Invalid update digest")?;
            let marker_name = if source == "xcmd" {
                binary("xcmd")
            } else {
                source.to_owned()
            };
            text.push_str(&format!("{marker_name} sha256:{hash}\n"));
        }
        fs::write(prepared.dir.path().join("release-marker"), text)
            .map_err(|e| format!("Cannot stage release marker: {e}"))?;
        entries.push(toml::Value::Table(toml::Table::from_iter([
            ("source".into(), "release-marker".into()),
            ("before".into(), file_state(&marker)?.into()),
            (
                "after".into(),
                hash_file(&prepared.dir.path().join("release-marker"))
                    .map_err(|e| e.to_string())?
                    .into(),
            ),
        ])));
        let manifest = toml::Table::from_iter([("files".into(), toml::Value::Array(entries))]);
        fs::write(
            prepared.dir.path().join("manifest.toml"),
            toml::to_string(&manifest).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("Cannot write update plan: {e}"))?;
        let helper = prepared.dir.path().join(binary("update-helper"));
        fs::copy(&self.exe, &helper).map_err(|e| format!("Cannot prepare update helper: {e}"))?;
        if hash_file(&helper).map_err(|e| e.to_string())? != self.exe_hash {
            return Err("The running executable changed; restart xcmd before updating".into());
        }
        let mut command = Command::new(helper);
        command.arg("--xcmd-update-helper").arg(prepared.dir.path()).arg(&self.exe);
        if !relaunch {
            command.arg(NO_RELAUNCH);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot start update helper: {e}"))?;
        self.helper_stdin = child.stdin.take();
        if self.helper_stdin.is_none() {
            return Err("Cannot communicate with update helper".into());
        }
        let prepared = self.prepared.take().ok_or("Update was lost")?;
        let _stage = prepared.dir.keep();
        self.installing = true;
        Ok(())
    }
}

struct Prepared {
    dir: tempfile::TempDir,
    release: Release,
    conflicts: Vec<String>,
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

fn file_state(path: &Path) -> Result<String, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            hash_file(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))
        }
        Ok(_) => Err(format!(
            "Cannot replace non-regular file {}",
            path.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok("missing".into()),
        Err(e) => Err(format!("Cannot inspect {}: {e}", path.display())),
    }
}

fn known_plugins(exe: &Path) -> BTreeMap<String, String> {
    let Some(dir) = exe.parent() else {
        return BTreeMap::new();
    };
    let Ok(marker) = fs::read_to_string(dir.join(".xcmd-release")) else {
        return BTreeMap::new();
    };
    marker
        .lines()
        .skip(2)
        .filter_map(|line| {
            let (name, hash) = line.split_once(" sha256:")?;
            PLUGINS
                .iter()
                .map(|p| binary(p))
                .any(|p| p == name)
                .then(|| (name.into(), hash.into()))
        })
        .collect()
}

fn snapshot(exe: &Path, exe_hash: &str) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let parent = exe.parent().ok_or("Invalid executable path")?;
    let known = known_plugins(exe);
    let mut conflicts = Vec::new();
    let mut before = BTreeMap::new();
    let main_state = file_state(exe)?;
    if main_state != exe_hash {
        return Err("The running executable changed; restart xcmd before updating".into());
    }
    before.insert("xcmd".into(), main_state);
    for plugin in PLUGINS {
        let name = binary(plugin);
        let path = parent.join(&name);
        let state = match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                "non-regular".to_owned()
            }
            _ => file_state(&path)?,
        };
        if state != "missing" && known.get(&name) != Some(&state) {
            conflicts.push(name.clone());
        }
        before.insert(name, state);
    }
    Ok((conflicts, before))
}

/// Downloads, unpacks and checks the release in a staging folder next to
/// xcmd. Returns `Err(CANCELLED)` soon after `progress.cancel` is set; the
/// staging folder is deleted on every error.
fn prepare(exe: &Path, exe_hash: &str, release: Release, progress: &Progress) -> Result<Prepared, String> {
    let cancelled = || progress.cancel.load(Ordering::Acquire);
    let parent = exe.parent().ok_or("Invalid executable path")?;
    let dir = tempfile::Builder::new()
        .prefix(".xcmd-update-")
        .tempdir_in(parent)
        .map_err(|e| format!("Cannot stage update in {}: {e}", parent.display()))?;
    let response = request(&release.url)
        .map_err(|e| if e == NO_RELEASES { GONE.to_owned() } else { e })?;
    if let Some(len) = response.header("Content-Length").and_then(|v| v.trim().parse::<u64>().ok()) {
        progress.total.store(len, Ordering::Relaxed);
    }
    let mut response = response.into_reader();
    let mut package = File::create(dir.path().join("package")).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancelled() {
            return Err(CANCELLED.into());
        }
        let n = response
            .read(&mut buffer)
            .map_err(|e| format!("Download failed: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        progress.received.store(total, Ordering::Relaxed);
        if total > MAX_PACKAGE {
            return Err("Update package is too large".into());
        }
        digest.update(&buffer[..n]);
        package
            .write_all(&buffer[..n])
            .map_err(|e| format!("Cannot stage package: {e}"))?;
    }
    if format!("{:x}", digest.finalize()) != release.digest {
        return Err("Update package checksum does not match".into());
    }
    drop(package);
    progress.verifying.store(true, Ordering::Relaxed);
    if cancelled() {
        return Err(CANCELLED.into());
    }
    extract(dir.path(), &release.name)?;
    if cancelled() {
        return Err(CANCELLED.into());
    }
    let (conflicts, before) = snapshot(exe, exe_hash)?;
    let mut after = BTreeMap::new();
    for source in std::iter::once("xcmd".to_owned()).chain(PLUGINS.into_iter().map(binary)) {
        after.insert(
            source.clone(),
            hash_file(&dir.path().join(source)).map_err(|e| e.to_string())?,
        );
    }
    Ok(Prepared {
        dir,
        release,
        conflicts,
        before,
        after,
    })
}

#[cfg(windows)]
fn extract(stage: &Path, asset: &str) -> Result<(), String> {
    let root = asset.strip_suffix(".zip").ok_or("Invalid ZIP asset")?;
    for name in std::iter::once(binary("xcmd")).chain(PLUGINS.into_iter().map(binary)) {
        let source = format!("{root}/{name}");
        let mut output = File::create(stage.join(if name == binary("xcmd") {
            "xcmd"
        } else {
            &name
        }))
        .map_err(|e| e.to_string())?;
        let package = File::open(stage.join("package")).map_err(|e| format!("Invalid update ZIP: {e}"))?;
        let size = read_zip_file(package, &source, &mut output, MAX_BINARY)
            .map_err(|e| format!("Cannot extract {source}: {e}"))?;
        if size == 0 {
            return Err(format!("Empty update executable: {source}"));
        }
    }
    Ok(())
}

/// Copies file `name` of ZIP `file` to `output`, checking its CRC; at most
/// `limit` bytes. The updater (and the plugin installer) read packages
/// themselves, so no archive plugin is needed to update or to install one.
#[cfg_attr(not(windows), allow(dead_code))]
fn read_zip_file(file: File, name: &str, output: &mut impl Write, limit: u64) -> io::Result<u64> {
    use rawzip::CompressionMethod;
    let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
    let mut buffer = vec![0; rawzip::RECOMMENDED_BUFFER_SIZE];
    let archive = rawzip::ZipArchive::from_seekable(file, &mut buffer).map_err(io::Error::other)?;
    let mut found = None;
    let mut entries = archive.entries(&mut buffer);
    while let Some(record) = entries.next_entry().map_err(io::Error::other)? {
        if record.is_dir() || record.file_path().as_ref() != name.as_bytes() {
            continue;
        }
        if record.flags().is_encrypted() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "Encrypted ZIP entries are not supported"));
        }
        if record.uncompressed_size_hint() > limit {
            return Err(invalid("ZIP entry exceeds the read limit"));
        }
        found = Some((record.wayfinder(), record.compression_method()));
        break;
    }
    let (wayfinder, method) = found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ZIP file not found"))?;
    let local = archive.get_entry(wayfinder).map_err(io::Error::other)?;
    let raw = local.reader();
    let reader: Box<dyn Read> = match method {
        CompressionMethod::STORE => Box::new(raw),
        CompressionMethod::DEFLATE => Box::new(flate2::read::DeflateDecoder::new(raw)),
        other => return Err(io::Error::new(io::ErrorKind::Unsupported, format!("Unsupported ZIP compression: {other:?}"))),
    };
    let mut verified = local.verifying_reader(reader);
    let copied = io::copy(&mut (&mut verified).take(limit + 1), output)?;
    if copied > limit {
        return Err(invalid("ZIP entry exceeds the read limit"));
    }
    Ok(copied)
}

#[cfg(unix)]
fn extract(stage: &Path, asset: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let root = asset.strip_suffix(".tar.gz").ok_or("Invalid tar asset")?;
    let names: HashSet<String> = std::iter::once("xcmd".to_owned())
        .chain(PLUGINS.into_iter().map(binary))
        .collect();
    let file = File::open(stage.join("package")).map_err(|e| e.to_string())?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut found = HashSet::new();
    for item in archive
        .entries()
        .map_err(|e| format!("Invalid update archive: {e}"))?
    {
        let mut item = item.map_err(|e| format!("Invalid update entry: {e}"))?;
        let path = item.path().map_err(|e| e.to_string())?;
        let Some(path) = path.to_str() else { continue };
        let Some(name) = path.strip_prefix(&format!("{root}/")) else {
            continue;
        };
        if !names.contains(name) {
            continue;
        }
        let name = name.to_owned();
        if !item.header().entry_type().is_file()
            || item.size() == 0
            || item.size() > MAX_BINARY
            || !found.insert(name.clone())
        {
            return Err(format!("Invalid or duplicate update executable: {name}"));
        }
        let output = stage.join(&name);
        let mut file = File::create(&output).map_err(|e| e.to_string())?;
        io::copy(&mut item, &mut file).map_err(|e| format!("Cannot extract {name}: {e}"))?;
        fs::set_permissions(output, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    if found != names {
        return Err("Update package is missing an executable".into());
    }
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn extract(_: &Path, _: &str) -> Result<(), String> {
    Err("Updates are unsupported on this platform".into())
}

struct PlanEntry {
    source: PathBuf,
    destination: PathBuf,
    before: String,
    after: String,
}

fn plan(stage: &Path, exe: &Path) -> Result<Vec<PlanEntry>, String> {
    let parent = exe.parent().ok_or("Invalid executable path")?;
    if stage.parent() != Some(parent)
        || !stage
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with(".xcmd-update-"))
    {
        return Err("Invalid update staging directory".into());
    }
    let manifest: toml::Table = fs::read_to_string(stage.join("manifest.toml"))
        .map_err(|e| format!("Cannot read update plan: {e}"))?
        .parse()
        .map_err(|e| format!("Invalid update plan: {e}"))?;
    let files = manifest
        .get("files")
        .and_then(toml::Value::as_array)
        .ok_or("Missing update files")?;
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut destinations = HashSet::new();
    for file in files {
        let table = file.as_table().ok_or("Invalid update file")?;
        let source = table
            .get("source")
            .and_then(toml::Value::as_str)
            .ok_or("Missing update source")?;
        let destination = if source == "xcmd" {
            exe.to_path_buf()
        } else if source == "release-marker" {
            parent.join(".xcmd-release")
        } else if PLUGINS.iter().map(|p| binary(p)).any(|p| p == source) {
            parent.join(source)
        } else {
            return Err("Invalid update source".into());
        };
        if !destinations.insert(destination.clone()) {
            return Err("Multiple update files target the same path".into());
        }
        if !seen.insert(source.to_owned()) {
            return Err("Duplicate update source".into());
        }
        let before = table
            .get("before")
            .and_then(toml::Value::as_str)
            .ok_or("Missing original file digest")?
            .to_owned();
        let after = table
            .get("after")
            .and_then(toml::Value::as_str)
            .ok_or("Missing update file digest")?
            .to_owned();
        let source = stage.join(source);
        if file_state(&source)? != after {
            return Err(format!("Staged file changed: {}", source.display()));
        }
        if file_state(&destination)? != before {
            return Err(format!(
                "File changed before update: {}",
                destination.display()
            ));
        }
        entries.push(PlanEntry {
            source,
            destination,
            before,
            after,
        });
    }
    if !seen.contains("xcmd") || !seen.contains("release-marker") {
        return Err("Incomplete update plan".into());
    }
    Ok(entries)
}

fn replace_files(stage: &Path, entries: &[PlanEntry]) -> Result<(), String> {
    let backup_dir = stage.join("backup");
    fs::create_dir(&backup_dir).map_err(|e| format!("Cannot create backup directory: {e}"))?;
    let mut backed_up = Vec::<usize>::new();
    let mut installed = Vec::<usize>::new();
    let result = (|| {
        for (i, entry) in entries.iter().enumerate() {
            if file_state(&entry.destination)? != entry.before {
                return Err(format!(
                    "File changed before replacement: {}",
                    entry.destination.display()
                ));
            }
            if entry.before != "missing" {
                let backup = backup_dir.join(i.to_string());
                let mut last_error = None;
                for _ in 0..100 {
                    match fs::rename(&entry.destination, &backup) {
                        Ok(()) => {
                            last_error = None;
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                            last_error = Some(error);
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(error) => {
                            return Err(format!(
                                "Cannot back up {}: {error}",
                                entry.destination.display()
                            ))
                        }
                    }
                }
                if let Some(error) = last_error {
                    return Err(format!(
                        "Cannot back up {}: {error}",
                        entry.destination.display()
                    ));
                }
                backed_up.push(i);
                if file_state(&backup)? != entry.before {
                    return Err(format!(
                        "File changed during replacement: {}",
                        entry.destination.display()
                    ));
                }
            }
            let parent = entry.destination.parent().ok_or("Invalid destination")?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)
                .map_err(|e| format!("Cannot stage replacement: {e}"))?;
            let mut source =
                File::open(&entry.source).map_err(|e| format!("Cannot read staged file: {e}"))?;
            io::copy(&mut source, &mut temp)
                .map_err(|e| format!("Cannot copy staged file: {e}"))?;
            temp.as_file()
                .set_permissions(source.metadata().map_err(|e| e.to_string())?.permissions())
                .map_err(|e| format!("Cannot set executable permissions: {e}"))?;
            temp.as_file()
                .sync_all()
                .map_err(|e| format!("Cannot flush staged file: {e}"))?;
            if hash_file(temp.path()).map_err(|e| format!("Cannot verify replacement: {e}"))?
                != entry.after
            {
                return Err(format!(
                    "Staged file changed during replacement: {}",
                    entry.source.display()
                ));
            }
            temp.persist_noclobber(&entry.destination).map_err(|e| {
                format!(
                    "Cannot install {}: {}",
                    entry.destination.display(),
                    e.error
                )
            })?;
            installed.push(i);
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for &i in installed.iter().rev() {
            let entry = &entries[i];
            match file_state(&entry.destination) {
                Ok(state) if state == entry.after => {
                    if let Err(e) = fs::remove_file(&entry.destination) {
                        failures.push(format!("{}: {e}", entry.destination.display()));
                    }
                }
                other => failures.push(format!(
                    "{} changed during rollback: {other:?}",
                    entry.destination.display()
                )),
            }
        }
        for &i in backed_up.iter().rev() {
            let entry = &entries[i];
            let backup = backup_dir.join(i.to_string());
            if let Err(e) = fs::hard_link(&backup, &entry.destination) {
                failures.push(format!("{}: {e}", entry.destination.display()));
            }
        }
        if failures.is_empty() {
            return Err(format!("{error}. Previous files were restored."));
        }
        return Err(format!(
            "{error}. Rollback failed: {}. Backups remain in {}",
            failures.join("; "),
            backup_dir.display()
        ));
    }
    Ok(())
}

/// The helper's last argument when xcmd closed with an update downloaded:
/// install, but don't start xcmd again.
pub const NO_RELAUNCH: &str = "--no-relaunch";

/// Where the helper leaves how a quiet install went (installed on exit),
/// next to xcmd: its message, then the staging folder to clean up.
fn quiet_result_file(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.join(".xcmd-update-result"))
}

/// At startup: how an update installed when xcmd last closed went, if one
/// was, as `--xcmd-update-result` gives it (the message, and the staging
/// folder to clean up); the note is removed.
pub fn take_quiet_result() -> Option<(String, Option<PathBuf>)> {
    let file = quiet_result_file(&std::env::current_exe().ok()?)?;
    let text = fs::read_to_string(&file).ok()?;
    let _ = fs::remove_file(&file);
    let mut lines = text.lines();
    let message = lines.next()?.to_owned();
    let stage = lines.next().filter(|l| !l.is_empty()).map(PathBuf::from);
    Some((message, stage))
}

/// Runs in a copy of the old executable; stdin closes when the original app
/// exits. Then starts xcmd again, unless `relaunch` is false (xcmd was
/// closed): then it leaves how it went for the next start.
pub fn helper(stage: &Path, exe: &Path, relaunch: bool) -> Result<(), String> {
    io::stdin()
        .read_to_end(&mut Vec::new())
        .map_err(|e| format!("Cannot wait for xcmd to exit: {e}"))?;
    let result = plan(stage, exe).and_then(|entries| replace_files(stage, &entries));
    let success = result.is_ok();
    let message = match result {
        Ok(()) => "Update installed successfully.".to_owned(),
        Err(error) => format!("Update failed: {error}"),
    };
    if !relaunch {
        let note = quiet_result_file(exe).ok_or("Invalid executable path")?;
        let stage = if success { stage.display().to_string() } else { String::new() };
        return fs::write(&note, format!("{message}\n{stage}\n")).map_err(|e| format!("{message} Cannot note it: {e}"));
    }
    let mut command = Command::new(exe);
    command.arg("--xcmd-update-result").arg(&message);
    if success {
        command.arg(stage);
    }
    command.spawn().map_err(|e| {
        format!(
            "{message} Cannot restart {}: {e}. Update files remain in {}",
            exe.display(),
            stage.display()
        )
    })?;
    Ok(())
}

pub fn clean_after_restart(stage: PathBuf) {
    std::thread::spawn(move || {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        if stage.parent() != exe.parent()
            || !stage
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with(".xcmd-update-"))
            || !stage.join("manifest.toml").is_file()
            || fs::symlink_metadata(&stage)
                .map_or(true, |m| !m.is_dir() || m.file_type().is_symlink())
        {
            eprintln!(
                "xcmd: refusing to remove invalid update staging directory {}",
                stage.display()
            );
            return;
        }
        for _ in 0..100 {
            match fs::remove_dir_all(&stage) {
                Ok(()) => return,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        eprintln!(
            "xcmd: cannot clean up update staging directory {}",
            stage.display()
        );
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_update_installed_on_exit_is_reported_at_the_next_start() {
        let note = super::quiet_result_file(&std::env::current_exe().unwrap()).unwrap();
        std::fs::write(&note, "Update installed successfully.\n/x/.xcmd-update-1\n").unwrap();
        let (message, stage) = super::take_quiet_result().expect("noted");
        assert_eq!(message, "Update installed successfully.");
        assert_eq!(stage, Some(std::path::PathBuf::from("/x/.xcmd-update-1")));
        assert!(!note.exists(), "said once");
        assert!(super::take_quiet_result().is_none());
    }

    use super::*;

    #[test]
    fn packages_are_read_without_an_archive_plugin() {
        use rawzip::CompressionMethod;
        let mut bytes = Vec::new();
        let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
        for (name, data, method) in [("pkg/xcmd.exe", &b"stored bytes"[..], CompressionMethod::STORE), ("pkg/big.exe", &[7u8; 5000][..], CompressionMethod::DEFLATE)] {
            let (mut file, config) = writer.new_file(name).compression_method(method).start().unwrap();
            if method == CompressionMethod::DEFLATE {
                let encoder = flate2::write::DeflateEncoder::new(&mut file, flate2::Compression::default());
                let mut sink = config.wrap(encoder);
                sink.write_all(data).unwrap();
                let (encoder, descriptor) = sink.finish().unwrap();
                encoder.finish().unwrap();
                file.finish(descriptor).unwrap();
            } else {
                let mut sink = config.wrap(&mut file);
                sink.write_all(data).unwrap();
                let (_, descriptor) = sink.finish().unwrap();
                file.finish(descriptor).unwrap();
            }
        }
        writer.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package");
        fs::write(&path, &bytes).unwrap();
        let read = |name: &str, limit: u64| {
            let mut out = Vec::new();
            read_zip_file(File::open(&path).unwrap(), name, &mut out, limit).map(|_| out)
        };
        assert_eq!(read("pkg/xcmd.exe", 100).unwrap(), b"stored bytes");
        assert_eq!(read("pkg/big.exe", 10_000).unwrap(), vec![7u8; 5000]);
        assert_eq!(read("pkg/missing.exe", 100).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(read("pkg/big.exe", 100).is_err(), "over the limit");
    }

    #[test]
    fn update_settings_of_installations_long_gone_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("xcmd.exe");
        std::fs::write(&here, b"").unwrap();
        let gone = dir.path().join("gone").join("xcmd.exe");
        let now = 100 * INTERVAL;
        let entry = |exe: Option<&Path>, checked: u64| {
            let mut t = toml::Table::new();
            if let Some(exe) = exe {
                t.insert("exe".into(), exe.to_string_lossy().into_owned().into());
            }
            t.insert("checked".into(), (checked as i64).into());
            toml::Value::Table(t)
        };
        let mut updates = toml::Table::new();
        updates.insert("this".into(), entry(Some(&gone), 0));
        updates.insert("present".into(), entry(Some(&here), 0));
        updates.insert("gone, recent".into(), entry(Some(&gone), now - INTERVAL));
        updates.insert("gone, old".into(), entry(Some(&gone), now - KEEP_GONE));
        updates.insert("old format, recent".into(), entry(None, now - INTERVAL));
        updates.insert("old format, old".into(), entry(None, 0));
        updates.insert("never checked, gone".into(), entry(Some(&gone), 0));
        updates.insert("not a table".into(), toml::Value::from(1));
        prune(&mut updates, "this", now);
        let mut kept: Vec<_> = updates.keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["gone, recent", "old format, recent", "present", "this"]);
    }

    fn metadata(channel: Channel, version: &str) -> String {
        let name = format!("xcmd-{version}-{}", target().unwrap());
        format!(
            r#"{{"draft":false,"prerelease":{},"assets":[{{"name":"{name}","digest":"sha256:{}","browser_download_url":"https://github.com/xcmd-io/xcmd/releases/download/tag/{name}"}}]}}"#,
            channel == Channel::Prerelease,
            "a".repeat(64)
        )
    }

    #[cfg(windows)]
    #[test]
    fn zip_extraction_does_not_extract_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        let asset = format!("xcmd-1.0-{}", target().unwrap());
        let root = asset.strip_suffix(".zip").unwrap();
        let mut writer =
            rawzip::ZipArchiveWriter::new(File::create(dir.path().join("package")).unwrap());
        for name in std::iter::once(binary("xcmd")).chain(PLUGINS.into_iter().map(binary)) {
            let (mut output, config) = writer.new_file(format!("{root}/{name}")).start().unwrap();
            let mut sink = config.wrap(&mut output);
            sink.write_all(b"binary").unwrap();
            let (_, descriptor) = sink.finish().unwrap();
            output.finish(descriptor).unwrap();
        }
        let unsafe_path = format!("{root}/../escape");
        let (mut output, config) = writer
            .new_file(rawzip::path::EntryPath::verbatim(unsafe_path.as_bytes()))
            .start()
            .unwrap();
        let mut sink = config.wrap(&mut output);
        sink.write_all(b"unsafe").unwrap();
        let (_, descriptor) = sink.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
        if extract(dir.path(), &asset).is_ok() {
            assert_eq!(fs::read(dir.path().join("xcmd")).unwrap(), b"binary");
        }
        assert!(!dir.path().join("escape").exists());
    }

    #[cfg(unix)]
    #[test]
    fn tar_extraction_rejects_duplicate_executables() {
        let dir = tempfile::tempdir().unwrap();
        let asset = format!("xcmd-1.0-{}", target().unwrap());
        let root = asset.strip_suffix(".tar.gz").unwrap();
        let writer = flate2::write::GzEncoder::new(
            File::create(dir.path().join("package")).unwrap(),
            flate2::Compression::default(),
        );
        let mut archive = tar::Builder::new(writer);
        for name in std::iter::once("xcmd".to_owned())
            .chain(PLUGINS.into_iter().map(binary))
            .chain(std::iter::once("xcmd".to_owned()))
        {
            let mut header = tar::Header::new_gnu();
            header.set_size(6);
            header.set_mode(0o755);
            header.set_cksum();
            archive
                .append_data(&mut header, format!("{root}/{name}"), &b"binary"[..])
                .unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        assert!(extract(dir.path(), &asset).is_err());
    }

    #[test]
    fn checks_channels_versions_and_metadata() {
        let release =
            parse_release(&metadata(Channel::Release, "1.2.0"), Channel::Release).unwrap();
        assert!(newer(&release, Some(Channel::Release), Some("1.1")));
        assert!(!newer(&release, Some(Channel::Release), Some("1.3")));
        assert!(newer(
            &release,
            Some(Channel::Prerelease),
            Some("20990101-000000")
        ));
        let pre = parse_release(
            &metadata(Channel::Prerelease, "20261129-010000"),
            Channel::Prerelease,
        )
        .unwrap();
        assert!(newer(
            &pre,
            Some(Channel::Prerelease),
            Some("20261129-000000")
        ));
        assert!(!newer(
            &pre,
            Some(Channel::Prerelease),
            Some("20261129-020000")
        ));
        assert!(newer(&pre, None, None));
        assert!(parse_release(&metadata(Channel::Release, "1.2.0"), Channel::Prerelease).is_err());
        assert!(parse_release(
            &metadata(Channel::Release, "1.2.0").replace("sha256:", "sha1:"),
            Channel::Release
        )
        .is_err());
        assert!(parse_release(
            &metadata(Channel::Release, "1.2.0")
                .replace("https://github.com/", "https://example.com/"),
            Channel::Release
        )
        .is_err());
    }

    #[test]
    fn automatic_restart_requires_opt_in_and_still_checks_staged_files() {
        for automatic in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join(binary("xcmd"));
            fs::write(&exe, b"app").unwrap();
            let mut updater = Updater::disabled();
            updater.enabled = true;
            updater.exe = exe.clone();
            updater.config.insert("checked".into(), (now() as i64).into());
            let (id, _) = updater.begin_download("xcmd-1.2.0.zip".into());
            updater.tx.send(Event::Downloaded(id, Ok(Prepared {
                dir: tempfile::tempdir().unwrap(),
                release: parse_release(&metadata(Channel::Release, "1.2.0"), Channel::Release).unwrap(),
                conflicts: Vec::new(),
                before: BTreeMap::new(),
                after: BTreeMap::new(),
            }))).unwrap();
            let ctx = egui::Context::default();
            let output = ctx.run_ui(egui::RawInput::default(), |_| updater.poll(&ctx, automatic));
            assert!(!output.viewport_output.values().any(|viewport| viewport.commands.contains(&egui::ViewportCommand::Close)));
            output.drop_without_applying_deltas();
            assert!(updater.downloaded());
            assert!(!updater.busy);
            if automatic {
                assert!(updater.status.starts_with("Cannot install update: "), "{}", updater.status);
                assert!(updater.status.contains("changed after the download"), "{}", updater.status);
            } else {
                assert_eq!(updater.status, "Update downloaded and verified. Restart when ready.");
            }
            assert_eq!(fs::read(&exe).unwrap(), b"app");
            let status = updater.status.clone();
            updater.poll(&ctx, true);
            assert_eq!(updater.status, status, "automatic restarts are only attempted when a download completes");
        }
    }

    #[test]
    fn automatic_restart_is_not_attempted_after_download_failure() {
        let mut updater = Updater::disabled();
        updater.enabled = true;
        updater.config.insert("checked".into(), (now() as i64).into());
        let (id, _) = updater.begin_download("xcmd-1.2.0.zip".into());
        updater.tx.send(Event::Downloaded(id, Err("digest mismatch".into()))).unwrap();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |_| updater.poll(&ctx, true));
        assert!(!output.viewport_output.values().any(|viewport| viewport.commands.contains(&egui::ViewportCommand::Close)));
        output.drop_without_applying_deltas();
        assert!(!updater.downloaded());
        assert_eq!(updater.status, "Update download failed: digest mismatch");
    }

    #[test]
    fn a_replaced_update_file_is_forgotten_and_checked_again() {
        let mut updater = Updater::disabled();
        updater.config.insert("checked".into(), (now() as i64).into());
        updater.config.insert("release".into(), "{}".into());
        updater.release = Some(Release {
            channel: Channel::Prerelease,
            name: "xcmd-1.2.0-x.zip".into(),
            digest: "0".repeat(64),
            url: String::new(),
        });
        updater.forget_release();
        assert!(!updater.available());
        assert!(updater.failure.is_none());
        assert!(updater.config.get("release").is_none());
        assert_eq!(check_wait(updater.last_checked().unwrap_or(0), now()), 0);
    }

    #[test]
    fn cancelled_download_frees_the_ui_and_its_late_result_is_ignored() {
        let mut updater = Updater::disabled();
        updater.enabled = true;
        updater.config.insert("checked".into(), (now() as i64).into());
        assert!(!updater.cancel_download(), "nothing to cancel");
        let (first, progress) = updater.begin_download("xcmd-1.2.0.zip".into());
        progress.received.store(1024, Ordering::Relaxed);
        let task = updater.download_task().unwrap();
        assert_eq!((task.received, task.total, task.verifying), (1024, None, false));
        assert!(updater.cancel_download());
        assert!(progress.cancel.load(Ordering::Acquire), "the thread is told to stop");
        assert!(!updater.busy);
        assert!(updater.download_task().is_none());
        assert_eq!(updater.status, "Update download cancelled");

        // A new download starts before the first thread notices.
        let (second, _) = updater.begin_download("xcmd-1.2.0.zip".into());
        assert_ne!(first, second);
        updater.tx.send(Event::Downloaded(first, Err(CANCELLED.into()))).unwrap();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |_| updater.poll(&ctx, false));
        output.drop_without_applying_deltas();
        assert!(updater.busy, "the late result does not end the new download");
        assert!(updater.download_task().is_some());
        assert_eq!(updater.status, "Downloading and verifying the update…");
    }

    #[test]
    fn checks_are_scheduled_after_24_hours() {
        assert_eq!(check_wait(100, 100), INTERVAL);
        assert_eq!(check_wait(100, 100 + INTERVAL - 1), 1);
        assert_eq!(check_wait(100, 100 + INTERVAL), 0);
        assert_eq!(check_wait(100, 99), INTERVAL);
    }

    #[test]
    fn updates_install_every_plugin_ci_packages() {
        // A plugin packaged but not listed here is never installed by an
        // update (as the SQL Server plugin wasn't).
        let ci = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml")).unwrap();
        let line = ci.lines().find(|l| l.trim_start().starts_with("for bin in ")).expect("the Package step's binaries");
        let packaged: Vec<&str> = line.trim().trim_start_matches("for bin in ").trim_end_matches("; do").split_whitespace().collect();
        let mut installed: Vec<&str> = std::iter::once("xcmd").chain(PLUGINS).collect();
        let mut packaged_sorted = packaged.clone();
        installed.sort_unstable();
        packaged_sorted.sort_unstable();
        assert_eq!(installed, packaged_sorted, "updater's PLUGINS against ci.yml: {line}");
    }

    #[test]
    fn recognizes_only_unchanged_bundled_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(binary("xcmd"));
        let plugin = binary(PLUGINS[0]);
        fs::write(&exe, b"app").unwrap();
        fs::write(dir.path().join(&plugin), b"original").unwrap();
        let digest = hash_file(&dir.path().join(&plugin)).unwrap();
        fs::write(
            dir.path().join(".xcmd-release"),
            format!("prerelease\nasset\n{plugin} sha256:{digest}\n"),
        )
        .unwrap();
        let app_hash = file_state(&exe).unwrap();
        assert!(snapshot(&exe, &app_hash).unwrap().0.is_empty());
        fs::write(dir.path().join(&plugin), b"custom").unwrap();
        assert_eq!(snapshot(&exe, &app_hash).unwrap().0, vec![plugin]);
    }

    #[test]
    fn replacement_rolls_back_after_a_later_failure() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".xcmd-update-test");
        fs::create_dir(&stage).unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let source = stage.join("new");
        fs::write(&first, b"old first").unwrap();
        fs::write(&second, b"old second").unwrap();
        fs::write(&source, b"new first").unwrap();
        let entries = vec![
            PlanEntry {
                source: source.clone(),
                destination: first.clone(),
                before: file_state(&first).unwrap(),
                after: file_state(&source).unwrap(),
            },
            PlanEntry {
                source: stage.join("missing"),
                destination: second.clone(),
                before: file_state(&second).unwrap(),
                after: "unused".into(),
            },
        ];
        let error = replace_files(&stage, &entries).unwrap_err();
        assert!(error.contains("Previous files were restored"), "{error}");
        assert_eq!(fs::read(first).unwrap(), b"old first");
        assert_eq!(fs::read(second).unwrap(), b"old second");
    }

    #[test]
    fn refuses_changed_or_unexpected_update_files() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".xcmd-update-test");
        fs::create_dir(&stage).unwrap();
        let exe = dir.path().join(binary("xcmd"));
        fs::write(&exe, b"old").unwrap();
        fs::write(stage.join("xcmd"), b"new").unwrap();
        fs::write(stage.join("release-marker"), b"marker").unwrap();
        let entry = |source: &str, before: &str, after: String| {
            toml::Value::Table(toml::Table::from_iter([
                ("source".into(), source.into()),
                ("before".into(), before.into()),
                ("after".into(), after.into()),
            ]))
        };
        let entries = vec![
            entry(
                "xcmd",
                &file_state(&exe).unwrap(),
                file_state(&stage.join("xcmd")).unwrap(),
            ),
            entry(
                "release-marker",
                "missing",
                file_state(&stage.join("release-marker")).unwrap(),
            ),
        ];
        fs::write(
            stage.join("manifest.toml"),
            toml::to_string(&toml::Table::from_iter([("files".into(), entries.into())])).unwrap(),
        )
        .unwrap();
        assert!(plan(&stage, &exe).is_ok());
        fs::write(&exe, b"changed").unwrap();
        assert!(plan(&stage, &exe).is_err());
        fs::write(stage.join("xcmd"), b"tampered").unwrap();
        assert!(plan(&stage, &exe).is_err());
    }

    #[test]
    fn helper_process_fixture() {
        if let (Some(stage), Some(exe)) = (
            std::env::var_os("XCMD_TEST_UPDATE_STAGE"),
            std::env::var_os("XCMD_TEST_UPDATE_EXE"),
        ) {
            helper(Path::new(&stage), Path::new(&exe), true).unwrap();
        }
    }

    #[test]
    fn helper_waits_for_parent_before_replacing() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(".xcmd-update-test");
        fs::create_dir(&stage).unwrap();
        let exe = dir.path().join(binary("xcmd"));
        fs::write(&exe, b"old executable").unwrap();
        #[cfg(windows)]
        fs::copy(
            PathBuf::from(std::env::var_os("COMSPEC").expect("COMSPEC")),
            stage.join("xcmd"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let runnable = stage.join("xcmd");
            fs::write(&runnable, b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&runnable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(stage.join("release-marker"), b"marker").unwrap();
        let entry = |source: &str, before: &str| {
            toml::Value::Table(toml::Table::from_iter([
                ("source".into(), source.into()),
                ("before".into(), before.into()),
                (
                    "after".into(),
                    file_state(&stage.join(source)).unwrap().into(),
                ),
            ]))
        };
        let entries = vec![
            entry("xcmd", &file_state(&exe).unwrap()),
            entry("release-marker", "missing"),
        ];
        fs::write(
            stage.join("manifest.toml"),
            toml::to_string(&toml::Table::from_iter([("files".into(), entries.into())])).unwrap(),
        )
        .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "updater::tests::helper_process_fixture",
                "--nocapture",
            ])
            .env("XCMD_TEST_UPDATE_STAGE", &stage)
            .env("XCMD_TEST_UPDATE_EXE", &exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(fs::read(&exe).unwrap(), b"old executable");
        drop(child.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "update helper did not exit"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            hash_file(&exe).unwrap(),
            hash_file(&stage.join("xcmd")).unwrap()
        );
        assert_eq!(
            fs::read(dir.path().join(".xcmd-release")).unwrap(),
            b"marker"
        );
    }
}
