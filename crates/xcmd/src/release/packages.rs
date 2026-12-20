//! Plugin packages in an update: the release's package assets, which of
//! them an update brings, unpacking each beside its installed versions, and
//! the helper's switch to the new version folders (undone if the rest of
//! the update fails).
//!
//! A package lives in `<plugins>/<id>/<version>/`, and `<id>/current.json`
//! names the version in use (see `xcmd_core::registry`). An update unpacks
//! into `<id>/.xcmd-update-*` while xcmd runs, and the helper renames that
//! folder to `<version>/` and rewrites `current.json` once xcmd has exited.
//! Older version folders go at the next start ([`clean`]).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use xcmd_protocol::json;
use xcmd_protocol::manifest::{self, Kind, Manifest};

use super::{Asset, MAX_BINARY, MAX_PACKAGE};

/// Prefix of the folders packages are unpacked into.
pub(crate) const STAGING: &str = ".xcmd-update-";

/// The plugins earlier releases shipped next to xcmd, and the package each
/// became (`None`: built into xcmd now). An update removes the copies the
/// release marker lists as unchanged, and installs their packages.
pub(crate) const LEGACY: [(&str, Option<&str>); 10] = [
    ("xcmd-plugin-local", None),
    ("xcmd-plugin-zip", Some("archives")),
    ("xcmd-plugin-s3", Some("s3")),
    ("xcmd-plugin-sftp", Some("sftp")),
    ("xcmd-plugin-mssql", Some("mssql")),
    ("xcmd-plugin-tar", Some("archives")),
    ("xcmd-plugin-gz", Some("archives")),
    ("xcmd-plugin-xz", Some("archives")),
    ("xcmd-plugin-7z", Some("archives")),
    ("xcmd-plugin-rar", Some("archives")),
];

/// The package whose formats xcmd itself opened before packages: installed
/// by the first update of an installation that had them built in.
pub(crate) const BUILT_IN_BEFORE: &str = "archives";

/// A package's asset in a release.
#[derive(Clone, Debug)]
pub(crate) struct PackageAsset {
    pub id: String,
    pub asset: Asset,
}

/// The package id of release asset `name`, if it is
/// `xcmd-plugin-<id>-<target>-<version><ext>`.
pub(crate) fn asset_package<'a>(name: &'a str, target: &str, version: &str, ext: &str) -> Option<&'a str> {
    let id = name
        .strip_prefix("xcmd-plugin-")?
        .strip_suffix(ext)?
        .strip_suffix(version)?
        .strip_suffix('-')?
        .strip_suffix(target)?
        .strip_suffix('-')?;
    manifest::valid_id(id).then_some(id)
}

/// A version folder's name: what `current.json` may name.
pub(crate) fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && !version.starts_with('.')
        && version.bytes().all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
}

/// The version `current.json` names in package folder `dir`.
fn current(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join("current.json")).ok()?;
    let version = json::parse(&text).ok()?.get("version")?.as_str()?.to_owned();
    valid_version(&version).then_some(version)
}

/// The installed packages under `root`, with their versions.
pub(crate) fn installed(root: &Path) -> BTreeMap<String, String> {
    let Ok(read) = fs::read_dir(root) else { return BTreeMap::new() };
    read.flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|id| manifest::valid_id(id))
        .filter_map(|id| Some((id.clone(), current(&root.join(&id))?)))
        .collect()
}

/// The packages of `release` an update to `version` brings: each one
/// installed at another version, and those in `migrating` (they replace
/// plugins an earlier release put next to xcmd) that aren't installed.
pub(crate) fn wanted<'a>(root: &Path, release: &'a [PackageAsset], version: &str, migrating: &HashSet<&str>) -> Vec<&'a PackageAsset> {
    let installed = installed(root);
    release
        .iter()
        .filter(|p| match installed.get(&p.id) {
            Some(v) => v != version,
            None => migrating.contains(p.id.as_str()),
        })
        .collect()
}

/// Unpacks package asset `archive` (released as `name`) into a new folder
/// `<root>/<id>/.xcmd-update-*`, and checks that it holds package `id` at
/// `version` with the executables its manifest names. The folder is
/// deleted when the result is dropped, unless kept.
pub(crate) fn unpack(archive: &Path, name: &str, root: &Path, id: &str, version: &str) -> Result<tempfile::TempDir, String> {
    let parent = root.join(id);
    fs::create_dir_all(&parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    let dir = tempfile::Builder::new()
        .prefix(STAGING)
        .tempdir_in(&parent)
        .map_err(|e| format!("Cannot stage the {id} plugin in {}: {e}", parent.display()))?;
    if let Some(top) = name.strip_suffix(".zip") {
        unpack_zip(archive, top, dir.path())?;
    } else if let Some(top) = name.strip_suffix(".tar.gz") {
        unpack_tar_gz(archive, top, dir.path())?;
    } else {
        return Err(format!("Unknown plugin package format: {name}"));
    }
    check(dir.path(), id, version)?;
    Ok(dir)
}

/// Folder `dir` holds package `id` at `version`, with its executables.
fn check(dir: &Path, id: &str, version: &str) -> Result<(), String> {
    let text = fs::read_to_string(dir.join(manifest::FILE_NAME))
        .map_err(|e| format!("The {id} plugin package has no manifest: {e}"))?;
    let m = Manifest::parse(&text).map_err(|e| format!("The {id} plugin package: {e}"))?;
    if m.id != id || m.version.as_deref() != Some(version) {
        return Err(format!(
            "The {id} plugin package holds {} {}",
            m.id,
            m.version.as_deref().unwrap_or("without a version")
        ));
    }
    for c in &m.contributions {
        let Kind::Executable(e) = &c.kind else { continue };
        let mut file = e.path.split('/').fold(dir.to_path_buf(), |p, part| p.join(part));
        if e.interpreter.is_empty() {
            let mut name = file.file_name().map(std::ffi::OsString::from).unwrap_or_default();
            name.push(std::env::consts::EXE_SUFFIX);
            file.set_file_name(name);
        }
        if !file.is_file() {
            return Err(format!("The {id} plugin package lacks {}", e.path));
        }
    }
    Ok(())
}

fn unsafe_path(path: &str) -> String {
    format!("Plugin package entry with an unsafe path: {path}")
}

/// Archive entry `path` as parts below folder `top`: `None` for `top`
/// itself, an error for anything outside it or unsafe on any system.
fn entry_parts<'a>(path: &'a str, top: &str) -> Result<Option<Vec<&'a str>>, String> {
    let rest = path.strip_prefix(top).ok_or_else(|| unsafe_path(path))?;
    if rest.is_empty() || rest == "/" {
        return Ok(None);
    }
    let rest = rest.strip_prefix('/').ok_or_else(|| unsafe_path(path))?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let parts: Vec<&str> = rest.split('/').collect();
    let bad = |p: &&str| {
        p.is_empty() || *p == "." || *p == ".." || p.contains(['\\', ':']) || p.chars().any(char::is_control)
    };
    if parts.iter().any(bad) {
        return Err(unsafe_path(path));
    }
    Ok(Some(parts))
}

fn under(dir: &Path, parts: &[&str]) -> PathBuf {
    parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part))
}

/// Writes `reader` to new file `target`, at most [`MAX_BINARY`] bytes, and
/// adds them to `total` (at most [`MAX_PACKAGE`]).
fn write_new(target: &Path, reader: &mut impl Read, total: &mut u64) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    let mut file = File::create_new(target).map_err(|e| format!("Cannot create {}: {e}", target.display()))?;
    let copied = io::copy(&mut reader.take(MAX_BINARY + 1), &mut file)
        .map_err(|e| format!("Cannot unpack {}: {e}", target.display()))?;
    *total += copied;
    if copied > MAX_BINARY || *total > MAX_PACKAGE {
        return Err("Plugin package is too large".into());
    }
    Ok(())
}

/// Unpacks what ZIP `archive` holds under folder `top` into `into`.
fn unpack_zip(archive: &Path, top: &str, into: &Path) -> Result<(), String> {
    use rawzip::CompressionMethod;
    let invalid = |e: &dyn std::fmt::Display| format!("Invalid plugin package: {e}");
    let file = File::open(archive).map_err(|e| invalid(&e))?;
    let mut buffer = vec![0; rawzip::RECOMMENDED_BUFFER_SIZE];
    let zip = rawzip::ZipArchive::from_seekable(file, &mut buffer).map_err(|e| invalid(&e))?;
    let mut items = Vec::new();
    let mut entries = zip.entries(&mut buffer);
    while let Some(record) = entries.next_entry().map_err(|e| invalid(&e))? {
        let path = std::str::from_utf8(record.file_path().as_ref())
            .map_err(|_| "Plugin package entry with a name that isn't UTF-8".to_owned())?
            .to_owned();
        if record.flags().is_encrypted() {
            return Err("Plugin package with encrypted entries".into());
        }
        items.push((path, record.is_dir(), record.wayfinder(), record.compression_method()));
    }
    let (mut files, mut total) = (HashSet::new(), 0u64);
    for (path, is_dir, wayfinder, method) in items {
        let Some(parts) = entry_parts(&path, top)? else { continue };
        let target = under(into, &parts);
        if is_dir {
            fs::create_dir_all(&target).map_err(|e| format!("Cannot create {}: {e}", target.display()))?;
            continue;
        }
        if wayfinder.uncompressed_size_hint() > MAX_BINARY || !files.insert(parts.join("/").to_lowercase()) {
            return Err(format!("Plugin package entry too large or twice: {path}"));
        }
        let local = zip.get_entry(wayfinder).map_err(|e| invalid(&e))?;
        let raw = local.reader();
        let reader: Box<dyn Read> = match method {
            CompressionMethod::STORE => Box::new(raw),
            CompressionMethod::DEFLATE => Box::new(flate2::read::DeflateDecoder::new(raw)),
            other => return Err(format!("Unsupported compression in the plugin package: {other:?}")),
        };
        write_new(&target, &mut local.verifying_reader(reader), &mut total)?;
    }
    Ok(())
}

/// Unpacks what gzipped tar `archive` holds under folder `top` into
/// `into`: folders and regular files only, executables kept executable.
#[cfg(unix)]
fn unpack_tar_gz(archive: &Path, top: &str, into: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let file = File::open(archive).map_err(|e| format!("Invalid plugin package: {e}"))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let (mut files, mut total) = (HashSet::new(), 0u64);
    for item in tar.entries().map_err(|e| format!("Invalid plugin package: {e}"))? {
        let mut item = item.map_err(|e| format!("Invalid plugin package entry: {e}"))?;
        let path = item.path().map_err(|e| e.to_string())?;
        let path = path.to_str().ok_or("Plugin package entry with a name that isn't UTF-8")?.to_owned();
        let Some(parts) = entry_parts(&path, top)? else { continue };
        let target = under(into, &parts);
        let kind = item.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(&target).map_err(|e| format!("Cannot create {}: {e}", target.display()))?;
            continue;
        }
        if !kind.is_file() {
            return Err(format!("Plugin package entry isn't a file or folder: {path}"));
        }
        if item.size() > MAX_BINARY || !files.insert(parts.join("/")) {
            return Err(format!("Plugin package entry too large or twice: {path}"));
        }
        let executable = item.header().mode().unwrap_or(0) & 0o111 != 0;
        write_new(&target, &mut item, &mut total)?;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(&target, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn unpack_tar_gz(_: &Path, _: &str, _: &Path) -> Result<(), String> {
    Err("tar.gz plugin packages are for Linux and macOS".into())
}

/// A package the helper switches to: folder `staged` becomes `dir`
/// (`<root>/<id>/<version>`), and `current` (its `current.json`) names it.
#[derive(Debug)]
pub(crate) struct Switch {
    staged: PathBuf,
    dir: PathBuf,
    current: PathBuf,
    version: String,
}

/// The packages of an update plan (`manifest.toml`'s `packages`), checked
/// against `root`, the plugin folder.
pub(crate) fn plan(manifest: &toml::Table, root: Option<&Path>) -> Result<Vec<Switch>, String> {
    let Some(list) = manifest.get("packages") else { return Ok(Vec::new()) };
    let list = list.as_array().ok_or("Invalid update packages")?;
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let root = root.ok_or("No plugin folder to update packages in")?;
    let mut ids = HashSet::new();
    let mut switches = Vec::new();
    for item in list {
        let table = item.as_table().ok_or("Invalid update package")?;
        let get = |key: &str| table.get(key).and_then(toml::Value::as_str).ok_or(format!("Missing update package {key}"));
        let (id, version, staged) = (get("id")?, get("version")?, PathBuf::from(get("staged")?));
        if !manifest::valid_id(id) || !valid_version(version) || !ids.insert(id.to_owned()) {
            return Err("Invalid update package".into());
        }
        let parent = root.join(id);
        let real_dir = fs::symlink_metadata(&staged).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if staged.parent() != Some(parent.as_path())
            || !staged.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(STAGING))
            || !real_dir
        {
            return Err(format!("Invalid staged package {}", staged.display()));
        }
        check(&staged, id, version)?;
        switches.push(Switch { dir: parent.join(version), current: parent.join("current.json"), staged, version: version.to_owned() });
    }
    Ok(switches)
}

/// A switch made, with the `current.json` it replaced, to undo it.
#[derive(Debug)]
pub(crate) struct Done {
    staged: PathBuf,
    dir: PathBuf,
    current: PathBuf,
    previous: Option<Vec<u8>>,
}

/// Writes `bytes` to `path` through a new file renamed over it.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::other("no folder"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map(|_| ()).map_err(|e| e.error)
}

fn switch_one(s: &Switch) -> Result<Done, String> {
    let previous = match fs::read(&s.current) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot read {}: {e}", s.current.display())),
    };
    if s.dir.exists() {
        let parent = s.current.parent().unwrap_or(Path::new(""));
        if current(parent).as_deref() == Some(s.version.as_str()) {
            return Err(format!("{} is in use already", s.dir.display()));
        }
        // Left by an update that failed, and not in use.
        fs::remove_dir_all(&s.dir).map_err(|e| format!("Cannot replace {}: {e}", s.dir.display()))?;
    }
    fs::rename(&s.staged, &s.dir).map_err(|e| format!("Cannot install {}: {e}", s.dir.display()))?;
    let text = format!("{{\"version\":\"{}\"}}\n", s.version);
    if let Err(e) = replace(&s.current, text.as_bytes()) {
        let _ = fs::rename(&s.dir, &s.staged);
        return Err(format!("Cannot write {}: {e}", s.current.display()));
    }
    Ok(Done { staged: s.staged.clone(), dir: s.dir.clone(), current: s.current.clone(), previous })
}

/// Switches every package to its new version; on a failure, undoes those
/// switched and says so.
pub(crate) fn switch(switches: &[Switch]) -> Result<Vec<Done>, String> {
    let mut done = Vec::new();
    for s in switches {
        match switch_one(s) {
            Ok(d) => done.push(d),
            Err(error) => {
                let failures = undo(&done);
                return Err(if failures.is_empty() {
                    error
                } else {
                    format!("{error}. Undoing failed: {}", failures.join("; "))
                });
            }
        }
    }
    Ok(done)
}

/// Undoes switches: each package back to the version it had (or none).
/// Returns what couldn't be undone.
pub(crate) fn undo(done: &[Done]) -> Vec<String> {
    let mut failures = Vec::new();
    for d in done.iter().rev() {
        let restored = match &d.previous {
            Some(bytes) => replace(&d.current, bytes),
            None => fs::remove_file(&d.current),
        };
        if let Err(e) = restored {
            failures.push(format!("{}: {e}", d.current.display()));
        }
        if let Err(e) = fs::rename(&d.dir, &d.staged) {
            failures.push(format!("{}: {e}", d.dir.display()));
        }
    }
    failures
}

/// Installs package `id` at `version` now (Settings → Plugins), from asset
/// file `archive` released as `name`: unpacked beside its other versions,
/// then made current. The version it replaces, if any, goes at the next
/// start.
pub(crate) fn install(archive: &Path, name: &str, root: &Path, id: &str, version: &str) -> Result<(), String> {
    let staged = unpack(archive, name, root, id, version)?.keep();
    let parent = root.join(id);
    let to = Switch { dir: parent.join(version), current: parent.join("current.json"), staged: staged.clone(), version: version.to_owned() };
    switch(&[to]).map(|_| ()).inspect_err(|_| {
        let _ = fs::remove_dir_all(&staged);
    })
}

/// Removes installed package `id`: its `current.json` first, so that it
/// is no longer found, then its folder. What can't go yet (a file still in
/// use) goes at a later start ([`clean`]).
pub(crate) fn remove(root: &Path, id: &str) -> Result<(), String> {
    if !manifest::valid_id(id) {
        return Err(format!("Invalid package id {id:?}"));
    }
    let dir = root.join(id);
    match fs::remove_file(dir.join("current.json")) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Cannot remove the {id} plugin: {e}")),
    }
    // Its programs may take a moment to exit and let go of their files.
    for _ in 0..20 {
        match fs::remove_dir_all(&dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Ok(())
}

/// How long a staging folder may stay: one younger may belong to a
/// download in progress in another xcmd.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

/// Removes, under plugin folder `root`, the versions of each package that
/// `current.json` no longer names (when the one it names is there), every
/// version of a package removed (no `current.json`), and staging folders
/// left a day ago or more. Best effort: a version still in use by another
/// xcmd may refuse to go, and goes at a later start.
pub(crate) fn clean(root: &Path) {
    let Ok(read) = fs::read_dir(root) else { return };
    for package in read.flatten() {
        let dir = package.path();
        if !package.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let in_use = current(&dir).filter(|v| dir.join(v).is_dir());
        let removed = !dir.join("current.json").exists();
        let Ok(versions) = fs::read_dir(&dir) else { continue };
        for entry in versions.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let Ok(name) = entry.file_name().into_string() else { continue };
            if !kind.is_dir() || in_use.as_deref() == Some(name.as_str()) {
                continue;
            }
            let stale = name.starts_with(STAGING)
                && entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| {
                    SystemTime::now().duration_since(t).is_ok_and(|age| age >= STALE)
                });
            if stale || ((in_use.is_some() || removed) && valid_version(&name)) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        if removed {
            // Only if nothing is left in it.
            let _ = fs::remove_dir(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_package(dir: &Path, id: &str, version: &str) {
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(
            dir.join("plugin.json"),
            format!(r#"{{"manifest":1,"id":"{id}","name":"P","version":"{version}","contributes":[{{"type":"executable","id":"files","path":"bin/xcmd-plugin-{id}","roles":["filesystem"],"name":"P"}}]}}"#),
        )
        .unwrap();
        fs::write(dir.join("bin").join(format!("xcmd-plugin-{id}{}", std::env::consts::EXE_SUFFIX)), "exe").unwrap();
    }

    #[test]
    fn package_assets_are_named_by_id_version_and_target() {
        fn id(name: &str) -> Option<&str> {
            asset_package(name, "x86_64-unknown-linux-gnu", "1.2.0-rc.1", ".tar.gz")
        }
        assert_eq!(id("xcmd-plugin-sftp-x86_64-unknown-linux-gnu-1.2.0-rc.1.tar.gz"), Some("sftp"));
        assert_eq!(id("xcmd-plugin-my-fs-x86_64-unknown-linux-gnu-1.2.0-rc.1.tar.gz"), Some("my-fs"));
        assert_eq!(id("xcmd-plugin-sftp-x86_64-unknown-linux-gnu-1.1.0.tar.gz"), None, "another version");
        assert_eq!(id("xcmd-plugin-sftp-aarch64-apple-darwin-1.2.0-rc.1.tar.gz"), None, "another target");
        assert_eq!(id("xcmd-x86_64-unknown-linux-gnu-1.2.0-rc.1.tar.gz"), None);
        assert_eq!(id("xcmd-plugin-Bad.Id-x86_64-unknown-linux-gnu-1.2.0-rc.1.tar.gz"), None);
        assert!(!valid_version("../1") && !valid_version(".1") && !valid_version("") && valid_version("20261219-120000"));
    }

    #[test]
    fn entry_paths_stay_in_their_folder() {
        assert_eq!(entry_parts("top/", "top").unwrap(), None);
        assert_eq!(entry_parts("top/bin/x", "top").unwrap(), Some(vec!["bin", "x"]));
        assert_eq!(entry_parts("top/bin/", "top").unwrap(), Some(vec!["bin"]));
        for bad in ["other/x", "topx/y", "top/../x", "top/./x", "top//x", "top/a\\b", "top/c:x", "/top/x"] {
            assert!(entry_parts(bad, "top").is_err(), "{bad}");
        }
    }

    #[test]
    fn updates_bring_installed_packages_at_other_versions_and_migrated_ones() {
        let root = tempfile::tempdir().unwrap();
        for (id, version) in [("sftp", "1.0"), ("s3", "2.0")] {
            fs::create_dir_all(root.path().join(id)).unwrap();
            fs::write(root.path().join(id).join("current.json"), format!(r#"{{"version":"{version}"}}"#)).unwrap();
        }
        fs::create_dir_all(root.path().join("mssql")).unwrap(); // no current.json: not installed
        let asset = |id: &str| PackageAsset { id: id.into(), asset: Asset { name: id.into(), digest: String::new(), url: String::new(), size: None } };
        let release = [asset("sftp"), asset("s3"), asset("mssql"), asset("archives")];
        let ids = |migrating: &[&str]| -> Vec<String> {
            let migrating = migrating.iter().copied().collect();
            wanted(root.path(), &release, "2.0", &migrating).into_iter().map(|p| p.id.clone()).collect()
        };
        assert_eq!(ids(&[]), ["sftp"]);
        assert_eq!(ids(&["archives", "s3"]), ["sftp", "archives"]);
    }

    #[cfg(unix)]
    #[test]
    fn tar_packages_unpack_beside_their_versions_and_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let name = "xcmd-plugin-demo-t-2.0.tar.gz";
        let make = |version: &str, extra: Option<(&str, tar::EntryType)>| {
            let source = dir.path().join("source");
            let _ = fs::remove_dir_all(&source);
            write_package(&source, "demo", version);
            let archive = dir.path().join("package");
            let gz = flate2::write::GzEncoder::new(File::create(&archive).unwrap(), flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            tar.append_dir_all("xcmd-plugin-demo-t-2.0", &source).unwrap();
            if let Some((path, kind)) = extra {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_cksum();
                tar.append_data(&mut header, path, io::empty()).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
            archive
        };
        let root = dir.path().join("plugins");
        let staged = unpack(&make("2.0", None), name, &root, "demo", "2.0").unwrap();
        assert_eq!(staged.path().parent().unwrap(), root.join("demo"));
        let exe = staged.path().join("bin").join("xcmd-plugin-demo");
        assert!(exe.is_file());
        assert!(unpack(&make("1.0", None), name, &root, "demo", "2.0").unwrap_err().contains("holds demo 1.0"));
        assert!(unpack(&make("2.0", None), name, &root, "other", "2.0").is_err());
        let link = make("2.0", Some(("xcmd-plugin-demo-t-2.0/link", tar::EntryType::Symlink)));
        assert!(unpack(&link, name, &root, "demo", "2.0").unwrap_err().contains("isn't a file or folder"));
        let outside = make("2.0", Some(("elsewhere/x", tar::EntryType::Regular)));
        assert!(unpack(&outside, name, &root, "demo", "2.0").unwrap_err().contains("unsafe path"));
        let staging: Vec<_> = fs::read_dir(root.join("demo")).unwrap().flatten().collect();
        assert_eq!(staging.len(), 1, "failed unpacks leave nothing behind");
    }

    #[test]
    fn zip_packages_unpack_with_their_folders() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("package");
        let mut writer = rawzip::ZipArchiveWriter::new(File::create(&archive).unwrap());
        let exe = format!("xcmd-plugin-demo{}", std::env::consts::EXE_SUFFIX);
        let manifest = r#"{"manifest":1,"id":"demo","name":"P","version":"2.0","contributes":[{"type":"executable","id":"files","path":"bin/xcmd-plugin-demo","roles":["filesystem"],"name":"P"}]}"#;
        writer.new_dir("top/bin/").create().unwrap();
        for (path, data) in [("top/plugin.json".to_owned(), manifest), (format!("top/bin/{exe}"), "exe")] {
            let (mut file, config) = writer.new_file(&path).start().unwrap();
            let mut sink = config.wrap(&mut file);
            io::Write::write_all(&mut sink, data.as_bytes()).unwrap();
            let (_, descriptor) = sink.finish().unwrap();
            file.finish(descriptor).unwrap();
        }
        writer.finish().unwrap();
        let root = dir.path().join("plugins");
        let staged = unpack(&archive, "top.zip", &root, "demo", "2.0").unwrap();
        assert_eq!(fs::read_to_string(staged.path().join("bin").join(&exe)).unwrap(), "exe");
    }

    #[cfg(unix)]
    #[test]
    fn packages_install_now_and_are_removed_with_their_versions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("plugins");
        let archive = |version: &str| {
            let source = dir.path().join(format!("source-{version}"));
            write_package(&source, "demo", version);
            let file = dir.path().join(format!("demo-{version}"));
            let gz = flate2::write::GzEncoder::new(File::create(&file).unwrap(), flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            tar.append_dir_all(format!("xcmd-plugin-demo-t-{version}"), &source).unwrap();
            tar.into_inner().unwrap().finish().unwrap();
            file
        };
        install(&archive("1.0"), "xcmd-plugin-demo-t-1.0.tar.gz", &root, "demo", "1.0").unwrap();
        assert_eq!(installed(&root), BTreeMap::from([("demo".into(), "1.0".into())]));
        let again = install(&archive("1.0"), "xcmd-plugin-demo-t-1.0.tar.gz", &root, "demo", "1.0").unwrap_err();
        assert!(again.contains("in use already"), "{again}");
        install(&archive("2.0"), "xcmd-plugin-demo-t-2.0.tar.gz", &root, "demo", "2.0").unwrap();
        assert_eq!(installed(&root), BTreeMap::from([("demo".into(), "2.0".into())]));
        let left = || -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(root.join("demo")).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        assert_eq!(left(), ["1.0", "2.0", "current.json"], "no staging folder left; 1.0 goes at the next start");

        remove(&root, "demo").unwrap();
        assert!(installed(&root).is_empty());
        assert!(!root.join("demo").exists());
        // What a removal couldn't delete goes at the next start.
        write_package(&root.join("demo").join("2.0"), "demo", "2.0");
        clean(&root);
        assert!(!root.join("demo").exists());
        assert!(remove(&root, "../x").is_err());
    }

    #[test]
    fn switching_installs_versions_and_undoing_restores_them() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        // sftp 1.0 installed; demo new.
        write_package(&root.join("sftp").join("1.0"), "sftp", "1.0");
        fs::write(root.join("sftp").join("current.json"), r#"{"version":"1.0"}"#).unwrap();
        let mut plan_items = Vec::new();
        for id in ["sftp", "demo"] {
            let staged = root.join(id).join(format!("{STAGING}x"));
            write_package(&staged, id, "2.0");
            plan_items.push(toml::Value::Table(toml::Table::from_iter([
                ("id".into(), id.into()),
                ("version".into(), "2.0".into()),
                ("staged".into(), staged.to_string_lossy().into_owned().into()),
            ])));
        }
        let table = toml::Table::from_iter([("packages".into(), toml::Value::Array(plan_items.clone()))]);
        let switches = plan(&table, Some(root)).unwrap();
        assert!(plan(&table, None).is_err());
        let done = switch(&switches).unwrap();
        assert_eq!(installed(root), BTreeMap::from([("demo".into(), "2.0".into()), ("sftp".into(), "2.0".into())]));
        assert!(root.join("sftp").join("1.0").is_dir(), "the old version stays until the next start");
        assert!(undo(&done).is_empty());
        assert_eq!(installed(root), BTreeMap::from([("sftp".into(), "1.0".into())]));
        assert!(root.join("demo").join(format!("{STAGING}x")).is_dir(), "back where it was staged");

        // A staged folder elsewhere, or not a package of that id, is refused.
        let mut moved = plan_items[0].as_table().unwrap().clone();
        moved.insert("staged".into(), root.join("demo").join(format!("{STAGING}x")).to_string_lossy().into_owned().into());
        assert!(plan(&toml::Table::from_iter([("packages".into(), toml::Value::Array(vec![moved.into()]))]), Some(root)).is_err());

        // The next start removes what isn't current.
        switch(&switches).unwrap();
        fs::create_dir(root.join("sftp").join(format!("{STAGING}fresh"))).unwrap();
        clean(root);
        let left: Vec<_> = fs::read_dir(root.join("sftp")).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        assert_eq!(left, [format!("{STAGING}fresh"), "2.0".into(), "current.json".into()]);
    }
}
