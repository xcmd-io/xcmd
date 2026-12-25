//! Releases on GitHub: their metadata, the assets of this platform (the
//! app and its plugin packages), and downloading them checked against
//! their SHA-256 digests. Shared by the updater and the plugin installer
//! (Settings → Plugins).

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use xcmd_protocol::json::{self, Json};

pub(crate) mod packages;

use packages::PackageAsset;

pub(crate) const MAX_METADATA: u64 = 2 * 1024 * 1024;

pub(crate) const MAX_PACKAGE: u64 = 600 * 1024 * 1024;

pub(crate) const MAX_BINARY: u64 = 500 * 1024 * 1024;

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
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Prerelease => "prerelease",
        }
    }
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "release" => Some(Self::Release),
            "prerelease" => Some(Self::Prerelease),
            _ => None,
        }
    }
}

/// A file of a release, as GitHub lists it.
#[derive(Clone, Debug)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) digest: String,
    pub(crate) url: String,
    pub(crate) size: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct Release {
    pub(crate) channel: Channel,
    pub(crate) name: String,
    pub(crate) digest: String,
    pub(crate) url: String,
    pub(crate) size: Option<u64>,
    /// The plugin packages released with it for this platform.
    pub(crate) packages: Vec<PackageAsset>,
    /// The catalog of its packages (`plugins-<version>.json`).
    pub(crate) catalog: Option<Asset>,
}

impl Release {
    /// Its version, from its app asset's name.
    pub(crate) fn version(&self) -> Option<&str> {
        asset_version(&self.name)
    }
}

/// This platform's release target, and the extension of its archives.
pub(crate) fn target() -> Result<(&'static str, &'static str), String> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Ok(("x86_64-pc-windows-msvc", ".zip"))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok(("x86_64-unknown-linux-gnu", ".tar.gz"))
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Ok(("aarch64-apple-darwin", ".tar.gz"))
    } else {
        Err("No release is available for this platform".into())
    }
}

pub(crate) fn parse_asset(asset: &Json) -> Result<Asset, String> {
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
    Ok(Asset {
        name: name.into(),
        digest: digest.into(),
        url: url.into(),
        size: asset.get("size").and_then(Json::as_u64),
    })
}

/// The release's app asset (`xcmd-<target>-<version>`) and its plugin
/// packages for this platform (`xcmd-plugin-<id>-<target>-<version>`).
/// The version comes last so that xcmd from before packages, which takes
/// the one asset named `xcmd-<anything>-<target>`, finds only the
/// compatibility archive (`xcmd-<version>-<target>`, xcmd with the plugins
/// it shipped), which this ignores.
pub(crate) fn parse_release(text: &str, channel: Channel) -> Result<Release, String> {
    let json = json::parse(text).map_err(|e| format!("Invalid release metadata: {e}"))?;
    if json.get("draft").and_then(Json::as_bool) != Some(false)
        || json.get("prerelease").and_then(Json::as_bool) != Some(channel == Channel::Prerelease)
    {
        return Err("The release does not match the selected channel".into());
    }
    let (triple, ext) = target()?;
    let prefix = format!("xcmd-{triple}-");
    let assets = json
        .get("assets")
        .and_then(Json::as_array)
        .ok_or("Release has no assets")?;
    let name_of = |asset: &Json| asset.get("name").and_then(Json::as_str).unwrap_or_default().to_owned();
    let mut apps = assets.iter().filter(|asset| {
        let name = name_of(asset);
        name.starts_with(&prefix) && name.ends_with(ext)
    });
    let app = apps
        .next()
        .ok_or("No package is available for this platform")?;
    if apps.next().is_some() {
        return Err("Release has multiple packages for this platform".into());
    }
    let app = parse_asset(app)?;
    let version = app.name[prefix.len()..app.name.len() - ext.len()].to_owned();
    if version.is_empty() {
        return Err("Invalid package name".into());
    }
    let mut packages: Vec<PackageAsset> = Vec::new();
    for asset in assets {
        let name = name_of(asset);
        let Some(id) = packages::asset_package(&name, triple, &version, ext) else { continue };
        if packages.iter().any(|p| p.id == id) {
            return Err(format!("Release has multiple {id} plugin packages for this platform"));
        }
        packages.push(PackageAsset { id: id.to_owned(), asset: parse_asset(asset)? });
    }
    let catalog_name = format!("plugins-{version}.json");
    let catalog = match assets.iter().find(|a| name_of(a) == catalog_name) {
        Some(asset) => Some(parse_asset(asset)?),
        None => None,
    };
    let Asset { name, digest, url, size } = app;
    Ok(Release { channel, name, digest, url, size, packages, catalog })
}

/// `release` as cached: a release-shaped JSON object with only the fields
/// that were checked.
pub(crate) fn release_json(release: &Release) -> String {
    let asset = |name: &str, digest: &str, url: &str, size: Option<u64>| {
        let mut members = vec![
            ("name".into(), Json::Str(name.into())),
            ("digest".into(), Json::Str(format!("sha256:{digest}"))),
            ("browser_download_url".into(), Json::Str(url.into())),
        ];
        if let Some(size) = size.and_then(|s| i64::try_from(s).ok()) {
            members.push(("size".into(), Json::Int(size)));
        }
        Json::Obj(members)
    };
    let assets = std::iter::once(asset(&release.name, &release.digest, &release.url, release.size))
        .chain(release.packages.iter().map(|p| asset(&p.asset.name, &p.asset.digest, &p.asset.url, p.asset.size)))
        .chain(release.catalog.iter().map(|c| asset(&c.name, &c.digest, &c.url, c.size)))
        .collect();
    let mut object = String::new();
    Json::Obj(vec![
        ("draft".into(), Json::Bool(false)),
        ("prerelease".into(), Json::Bool(release.channel == Channel::Prerelease)),
        ("assets".into(), Json::Arr(assets)),
    ])
    .write_to(&mut object);
    object
}

// (rustls deprecates ring for having no post-quantum key exchange; it builds
// everywhere without more tools.)
#[allow(deprecated)]
pub(crate) fn request(url: &str) -> Result<ureq::http::Response<ureq::Body>, String> {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider).build())
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .timeout_per_write(Some(Duration::from_secs(60)))
        .user_agent("xcmd-updater")
        .build()
        .into();
    agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            // Said without the address: what went wrong, not where.
            ureq::Error::StatusCode(NOT_FOUND) => NO_RELEASES.to_owned(),
            ureq::Error::StatusCode(code) => format!("GitHub answered with error {code}"),
            other => format!("couldn't reach GitHub ({other})"),
        })
}

pub(crate) const NOT_FOUND: u16 = 404;

/// What a check says when the channel has nothing published yet (no
/// release made, only prereleases): not a failure.
pub const NO_RELEASES: &str = "Nothing has been published on this channel yet";

/// What a download says when the release it was checked against has since
/// been replaced on GitHub: the cached release is stale.
pub(crate) const GONE: &str = "The update's file is no longer on GitHub";

/// Small asset `asset` (the catalog) as text, checked against its digest.
pub(crate) fn fetch_text(asset: &Asset) -> Result<String, String> {
    let mut bytes = Vec::new();
    request(&asset.url)?
        .into_body()
        .into_reader()
        .take(MAX_METADATA + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_METADATA {
        return Err(format!("{} is too large", asset.name));
    }
    if xcmd_core::hex(&Sha256::digest(&bytes)) != asset.digest {
        return Err(format!("{} checksum does not match", asset.name));
    }
    String::from_utf8(bytes).map_err(|_| format!("{} isn't UTF-8", asset.name))
}

/// A package of a release's catalog, as Settings → Plugins and the offers
/// show it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CatalogEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    /// Its contributions as its manifest declares them (the catalog leaves
    /// out the files they name): which archives it opens, which file
    /// systems it adds…
    pub(crate) contributions: Vec<xcmd_protocol::manifest::Contribution>,
}

impl CatalogEntry {
    /// It opens archive `name` whose first bytes are `prefix`: by its
    /// content (`None`: only by its name, as the match by name says).
    pub(crate) fn opens(&self, name: &str, prefix: Option<&[u8]>) -> bool {
        self.container_rules().any(|rules| match prefix {
            Some(prefix) => rules.matches_content(prefix),
            None => rules.matches_name(name),
        })
    }

    /// It creates archives (Pack).
    pub(crate) fn creates(&self) -> bool {
        self.container_rules().any(|rules| rules.create.is_some())
    }

    pub(crate) fn container_rules(&self) -> impl Iterator<Item = &xcmd_protocol::ContainerRules> {
        self.contributions.iter().filter_map(|c| match &c.kind {
            xcmd_protocol::manifest::Kind::Executable(e) => e.container.as_ref(),
            _ => None,
        })
    }

    /// It adds file system `key` (a long key).
    pub(crate) fn adds_file_system(&self, key: &str) -> bool {
        self.contributions.iter().any(|c| {
            matches!(&c.kind, xcmd_protocol::manifest::Kind::Executable(e) if e.serves(xcmd_protocol::manifest::role::FILESYSTEM))
                && xcmd_protocol::manifest::key(&self.id, &c.id) == key
        })
    }
}

/// The packages of catalog `text` (`plugins-<version>.json`, written by
/// scripts/plugin-catalog.py), which must be of `version`.
pub(crate) fn parse_catalog(text: &str, version: &str) -> Result<Vec<CatalogEntry>, String> {
    let json = json::parse(text).map_err(|e| format!("Invalid plugin catalog: {e}"))?;
    if json.get("catalog").and_then(Json::as_i64) != Some(1) {
        return Err("Unknown plugin catalog format".into());
    }
    if json.get("version").and_then(Json::as_str) != Some(version) {
        return Err("The plugin catalog is of another version".into());
    }
    let packages = json.get("packages").and_then(Json::as_array).ok_or("The plugin catalog lists no packages")?;
    let mut entries = Vec::new();
    for package in packages {
        let text = |key: &str| package.get(key).and_then(Json::as_str).unwrap_or_default().to_owned();
        let id = text("id");
        if !xcmd_protocol::manifest::valid_id(&id) {
            return Err(format!("Invalid package id in the plugin catalog: {id:?}"));
        }
        let name = match text("name") {
            name if name.is_empty() => id.clone(),
            name => name,
        };
        // Its contributions, read as a manifest's: the files they name are
        // left out of the catalog, so stand-ins take their place.
        let contributes: Vec<Json> = package.get("contributes").and_then(Json::as_array).unwrap_or_default().iter().map(|c| {
            let mut members = c.as_object().unwrap_or_default().to_vec();
            if !members.iter().any(|(k, _)| k == "path") {
                members.push(("path".into(), Json::Str("bin/catalog".into())));
            }
            Json::Obj(members)
        }).collect();
        let manifest = Json::Obj(vec![
            ("manifest".into(), Json::Int(1)),
            ("id".into(), Json::Str(id.clone())),
            ("name".into(), Json::Str(name.clone())),
            ("contributes".into(), Json::Arr(contributes)),
        ]);
        let contributions = xcmd_protocol::manifest::Manifest::from_json(&manifest)
            .map_err(|e| format!("The plugin catalog's {id}: {e}"))?
            .contributions;
        entries.push(CatalogEntry { id, name, description: text("description"), contributions });
    }
    Ok(entries)
}

pub(crate) fn check(channel: Channel) -> Result<Release, String> {
    let endpoint = match channel {
        Channel::Release => "https://api.github.com/repos/xcmd-io/xcmd/releases/latest",
        Channel::Prerelease => "https://api.github.com/repos/xcmd-io/xcmd/releases/tags/prerelease",
    };
    let mut text = String::new();
    request(endpoint)?
        .into_body()
        .into_reader()
        .take(MAX_METADATA + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_METADATA {
        return Err("Release metadata is too large".into());
    }
    parse_release(&text, channel)
}

pub(crate) fn hash_file(path: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => hash.update(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(xcmd_core::hex(&hash.finalize()))
}

/// The version of app asset `name`: `xcmd-<target>-<version>`, or as
/// named before packages (`xcmd-<version>-<target>`, which release
/// markers written then hold).
pub(crate) fn asset_version(name: &str) -> Option<&str> {
    let (triple, ext) = target().ok()?;
    let rest = name.strip_prefix("xcmd-")?.strip_suffix(ext)?;
    let version = match rest.strip_prefix(triple).and_then(|r| r.strip_prefix('-')) {
        Some(version) => version,
        None => rest.strip_suffix(triple)?.strip_suffix('-')?,
    };
    (!version.is_empty()).then_some(version)
}

/// Shared between the UI and the thread that downloads and verifies.
#[derive(Default)]
pub(crate) struct Progress {
    pub(crate) cancel: AtomicBool,
    pub(crate) received: AtomicU64,
    /// From `Content-Length`; 0 when the server does not say.
    pub(crate) total: AtomicU64,
    /// Downloaded; now unpacking and checking the files.
    pub(crate) verifying: AtomicBool,
}

pub(crate) const CANCELLED: &str = "Cancelled";

/// Downloads `url` to new file `to`, checking its SHA-256 `digest`, and
/// counts it in `progress` (whose total grows by the length the server
/// gives when the asset's `size` wasn't known).
pub(crate) fn fetch(url: &str, digest: &str, size: Option<u64>, to: &Path, progress: &Progress) -> Result<(), String> {
    let cancelled = || progress.cancel.load(Ordering::Acquire);
    let response = request(url)
        .map_err(|e| if e == NO_RELEASES { GONE.to_owned() } else { e })?;
    if size.is_none() {
        if let Some(len) = response.headers().get("Content-Length").and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok()) {
            progress.total.fetch_add(len, Ordering::Relaxed);
        }
    }
    let mut response = response.into_body().into_reader();
    let mut file = File::create(to).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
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
        progress.received.fetch_add(n as u64, Ordering::Relaxed);
        if total > MAX_PACKAGE {
            return Err("Update package is too large".into());
        }
        hash.update(&buffer[..n]);
        file.write_all(&buffer[..n])
            .map_err(|e| format!("Cannot stage package: {e}"))?;
    }
    if xcmd_core::hex(&hash.finalize()) != digest {
        return Err("Update package checksum does not match".into());
    }
    Ok(())
}
