//! The plugin registry: every package xcmd finds, read from manifests
//! without starting anything.
//!
//! Packages come from, in this order (the first with a contribution key
//! wins, later ones are kept as overridden):
//!
//! 1. loose `xcmd-plugin-*` executables next to xcmd (dev builds, overrides,
//!    third-party plugins): each is read as the one contribution its
//!    `hello` names. xcmd asks it once, and keeps the answer in a cache by
//!    path, size and modification time.
//! 2. the package folders in `XCMD_PLUGIN_PATH` (separated as `PATH` is).
//! 3. the installed packages ([`crate::config::plugins_dir`]).
//! 4. the packages built into xcmd (Local files).

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use xcmd_protocol::json::{self, Json};
use xcmd_protocol::manifest::{self, Executable, Kind, Manifest};
use xcmd_protocol::PluginInfo;

/// The file name prefix of loose plugin executables.
pub const LOOSE_PREFIX: &str = "xcmd-plugin-";

/// The environment variable listing package folders that aren't installed.
pub const PLUGIN_PATH_VAR: &str = "XCMD_PLUGIN_PATH";

/// How long a loose executable may take to answer `hello` when asked.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Where a contribution comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Loose,
    PluginPath,
    Installed,
    BuiltIn,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Loose => "next to xcmd",
            Origin::PluginPath => "from XCMD_PLUGIN_PATH",
            Origin::Installed => "installed",
            Origin::BuiltIn => "built in",
        }
    }
}

/// How an executable is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// xcmd itself, with these arguments (`--plugin local`).
    BuiltIn(Vec<String>),
    /// A program, with arguments (an interpreter's, then the script).
    Program { program: PathBuf, args: Vec<OsString> },
}

impl Launch {
    /// The command that starts it, without arguments of its role.
    pub fn command(&self) -> io::Result<Command> {
        Ok(match self {
            Launch::BuiltIn(args) => {
                let mut command = Command::new(std::env::current_exe()?);
                command.args(args);
                command
            }
            Launch::Program { program, args } => {
                let mut command = Command::new(program);
                command.args(args);
                command
            }
        })
    }

    /// The file it runs (for messages and for staleness checks).
    pub fn file(&self) -> Option<&Path> {
        match self {
            Launch::BuiltIn(_) => None,
            Launch::Program { program, args } => Some(args.last().map(Path::new).unwrap_or(program)),
        }
    }
}

/// A package as found.
#[derive(Debug, Clone)]
pub struct Package {
    pub manifest: Manifest,
    /// Its folder; None for built-in and loose ones.
    pub dir: Option<PathBuf>,
    pub origin: Origin,
}

/// An executable contribution, with how to start it.
#[derive(Debug, Clone)]
pub struct Entry {
    /// `package.contribution`.
    pub key: String,
    /// Index into [`Registry::packages`].
    pub package: usize,
    pub exe: Executable,
    pub launch: Launch,
    pub origin: Origin,
}

impl Entry {
    pub fn contribution(&self) -> &str {
        manifest::split_key(&self.key).map_or("", |(_, c)| c)
    }

    pub fn package_id(&self) -> &str {
        manifest::split_key(&self.key).map_or("", |(p, _)| p)
    }
}

/// Everything found.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub packages: Vec<Package>,
    pub entries: Vec<Entry>,
    /// Contributions found again in a later source, by key and that source.
    pub overridden: Vec<(String, Origin)>,
    /// What couldn't be read, for Settings → Plugins and the log.
    pub problems: Vec<String>,
}

/// Where to look; [`Sources::system`] for the real ones.
pub struct Sources {
    /// xcmd's own folder (loose executables).
    pub exe_dir: Option<PathBuf>,
    pub plugin_path: Vec<PathBuf>,
    pub installed: Option<PathBuf>,
    /// The cache of loose executables' answers.
    pub cache_file: Option<PathBuf>,
    /// Packages built into xcmd, with how to start each executable (by
    /// contribution id).
    pub built_in: Vec<(Manifest, Vec<(String, Launch)>)>,
}

impl Sources {
    pub fn system(built_in: Vec<(Manifest, Vec<(String, Launch)>)>) -> Sources {
        Sources {
            exe_dir: std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)),
            plugin_path: std::env::var_os(PLUGIN_PATH_VAR)
                .map(|v| std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect())
                .unwrap_or_default(),
            installed: crate::config::plugins_dir(),
            cache_file: crate::config::cache_dir().map(|d| d.join("plugins.json")),
            built_in,
        }
    }
}

/// The package built into xcmd and xcmd-cli: Local files, run by the
/// program itself with `--plugin local`.
pub fn local_package() -> (Manifest, Vec<(String, Launch)>) {
    let manifest = Manifest::parse(r#"{"manifest":1,"id":"local","name":"Local files",
        "description":"Files and folders on this computer",
        "contributes":[{"type":"executable","id":"files","path":"xcmd","roles":["filesystem"],
                        "name":"Local files","root_icon":"drive"}]}"#)
        .expect("built-in manifest");
    (manifest, vec![("files".into(), Launch::BuiltIn(vec!["--plugin".into(), "local".into()]))])
}

/// Asks a loose executable for its `hello` (the real one starts it).
pub type Probe<'a> = &'a dyn Fn(&Launch) -> io::Result<PluginInfo>;

/// Starts the executable, reads its `hello` and stops it.
pub fn probe(launch: &Launch) -> io::Result<PluginInfo> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let timer = cancelled.clone();
    std::thread::spawn(move || {
        std::thread::sleep(PROBE_TIMEOUT);
        timer.store(true, Ordering::Release);
    });
    let host = crate::host::PluginHost::spawn_cancellable(launch.command()?, Arc::new(|| {}), &cancelled)?;
    Ok(host.info.clone())
}

impl Registry {
    /// Finds every package, with the real sources and probe.
    pub fn discover(built_in: Vec<(Manifest, Vec<(String, Launch)>)>) -> Registry {
        Registry::discover_in(&Sources::system(built_in), &probe)
    }

    pub fn discover_in(sources: &Sources, probe: Probe<'_>) -> Registry {
        let mut registry = Registry::default();
        let mut seen = HashSet::new();
        if let Some(dir) = &sources.exe_dir {
            let mut cache = Cache::load(sources.cache_file.as_deref());
            for (manifest, launch) in loose(dir, &mut cache, probe, &mut registry.problems) {
                registry.add(manifest, None, Origin::Loose, |_, _| Some(launch.clone()), &mut seen);
            }
            cache.save();
        }
        for dir in &sources.plugin_path {
            match read_manifest(dir) {
                Ok(manifest) => {
                    let exe_dir = sources.exe_dir.clone();
                    registry.add(manifest, Some(dir.clone()), Origin::PluginPath, |_, exe| {
                        Some(resolve(dir, exe, exe_dir.as_deref()))
                    }, &mut seen);
                }
                Err(e) => registry.problems.push(format!("{}: {e}", dir.display())),
            }
        }
        if let Some(root) = &sources.installed {
            for (dir, result) in installed(root) {
                match result {
                    Ok(manifest) => {
                        registry.add(manifest, Some(dir.clone()), Origin::Installed, |_, exe| Some(resolve(&dir, exe, None)), &mut seen);
                    }
                    Err(e) => registry.problems.push(format!("{}: {e}", dir.display())),
                }
            }
        }
        for (manifest, launches) in &sources.built_in {
            registry.add(manifest.clone(), None, Origin::BuiltIn, |id, _| {
                launches.iter().find(|(c, _)| c == id).map(|(_, l)| l.clone())
            }, &mut seen);
        }
        registry
    }

    fn add(
        &mut self,
        manifest: Manifest,
        dir: Option<PathBuf>,
        origin: Origin,
        launch: impl Fn(&str, &Executable) -> Option<Launch>,
        seen: &mut HashSet<String>,
    ) {
        let package = self.packages.len();
        let mut added = false;
        for c in &manifest.contributions {
            let key = manifest::key(&manifest.id, &c.id);
            if let Kind::Executable(exe) = &c.kind {
                if !seen.insert(key.clone()) {
                    self.overridden.push((key, origin));
                    continue;
                }
                let Some(launch) = launch(&c.id, exe) else { continue };
                self.entries.push(Entry { key, package, exe: exe.clone(), launch, origin });
                added = true;
            } else if seen.insert(key.clone()) {
                added = true;
            } else {
                self.overridden.push((key, origin));
            }
        }
        if added {
            self.packages.push(Package { manifest, dir, origin });
        }
    }

    pub fn entry(&self, key: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.key == key)
    }

    /// The executables serving `role`, in the order found.
    pub fn serving<'a>(&'a self, role: &'a str) -> impl Iterator<Item = &'a Entry> {
        self.entries.iter().filter(move |e| e.exe.serves(role))
    }

    pub fn package_of(&self, entry: &Entry) -> &Package {
        &self.packages[entry.package]
    }
}

fn read_manifest(dir: &Path) -> Result<Manifest, String> {
    let text = fs::read_to_string(dir.join(manifest::FILE_NAME)).map_err(|e| e.to_string())?;
    Manifest::parse(&text)
}

/// The executable a manifest names, in `dir`; for a source folder
/// (`fallback`), the one of that file name next to xcmd if `dir` has none.
fn resolve(dir: &Path, exe: &Executable, fallback: Option<&Path>) -> Launch {
    let mut file = dir.to_path_buf();
    for part in exe.path.split('/') {
        file.push(part);
    }
    if !exe.interpreter.is_empty() {
        let mut args: Vec<OsString> = exe.interpreter[1..].iter().map(OsString::from).collect();
        args.push(file.into_os_string());
        return Launch::Program { program: PathBuf::from(&exe.interpreter[0]), args };
    }
    let mut name = file.file_name().map(OsString::from).unwrap_or_default();
    name.push(std::env::consts::EXE_SUFFIX);
    file.set_file_name(&name);
    if let Some(next_to_xcmd) = fallback.map(|d| d.join(&name)).filter(|_| !file.is_file()) {
        file = next_to_xcmd;
    }
    Launch::Program { program: file, args: Vec::new() }
}

/// The installed packages: each `<root>/<id>/current.json` names the
/// version folder whose manifest is read.
fn installed(root: &Path) -> Vec<(PathBuf, Result<Manifest, String>)> {
    let Ok(read) = fs::read_dir(root) else { return Vec::new() };
    let mut ids: Vec<String> = read.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|id| manifest::valid_id(id))
        .collect();
    ids.sort();
    ids.into_iter().filter_map(|id| {
        let current = fs::read_to_string(root.join(&id).join("current.json")).ok()?;
        let version = json::parse(&current).ok()?.get("version")?.as_str()?.to_owned();
        if version.is_empty() || version.contains(['/', '\\']) || version.starts_with('.') {
            return None;
        }
        let dir = root.join(&id).join(&version);
        let result = read_manifest(&dir).and_then(|m| {
            if m.id == id { Ok(m) } else { Err(format!("its manifest is package {:?}", m.id)) }
        });
        Some((dir, result))
    }).collect()
}

/// The loose executables in `dir`, as one-contribution manifests.
fn loose(dir: &Path, cache: &mut Cache, probe: Probe<'_>, problems: &mut Vec<String>) -> Vec<(Manifest, Launch)> {
    let Ok(read) = fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<(String, PathBuf)> = read.flatten().filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        let stem = name.strip_prefix(LOOSE_PREFIX)?;
        let id = if std::env::consts::EXE_SUFFIX.is_empty() { stem } else { stem.strip_suffix(std::env::consts::EXE_SUFFIX)? };
        // `xcmd-plugin-zip.d` and the like are no plugins.
        if !manifest::valid_id(id) || !is_executable(&entry.path()) {
            return None;
        }
        Some((id.to_owned(), entry.path()))
    }).collect();
    files.sort();
    files.into_iter().filter_map(|(id, path)| {
        let launch = Launch::Program { program: path.clone(), args: Vec::new() };
        let stamp = stamp(&path)?;
        let manifest = match cache.get(&path, stamp) {
            Some(m) => m,
            None => match probe(&launch) {
                Ok(info) => {
                    let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let m = Manifest::from_hello(&info, &id, &file);
                    cache.put(&path, stamp, &m);
                    m
                }
                Err(e) => {
                    problems.push(format!("{}: {e}", path.display()));
                    return None;
                }
            },
        };
        Some((manifest, launch))
    }).collect()
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// A file's size and modification time, for the cache.
fn stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), modified))
}

/// What loose executables told about themselves, by path, size and time.
struct Cache {
    file: Option<PathBuf>,
    entries: Vec<(String, (u64, u128), Manifest)>,
    used: HashSet<String>,
    changed: bool,
}

impl Cache {
    fn load(file: Option<&Path>) -> Cache {
        let mut entries = Vec::new();
        if let Some(text) = file.and_then(|f| fs::read_to_string(f).ok()) {
            if let Ok(v) = json::parse(&text) {
                for e in v.get("entries").and_then(Json::as_array).unwrap_or_default() {
                    let (Some(path), Some(size), Some(time), Some(m)) = (
                        e.get("path").and_then(Json::as_str),
                        e.get("size").and_then(Json::as_u64),
                        e.get("modified").and_then(Json::as_str).and_then(|t| t.parse::<u128>().ok()),
                        e.get("manifest").and_then(|m| Manifest::from_json(m).ok()),
                    ) else { continue };
                    entries.push((path.to_owned(), (size, time), m));
                }
            }
        }
        Cache { file: file.map(Path::to_path_buf), entries, used: HashSet::new(), changed: false }
    }

    fn get(&mut self, path: &Path, stamp: (u64, u128)) -> Option<Manifest> {
        let key = path.to_string_lossy().into_owned();
        let found = self.entries.iter().find(|(p, s, _)| *p == key && *s == stamp).map(|(_, _, m)| m.clone());
        if found.is_some() {
            self.used.insert(key);
        }
        found
    }

    fn put(&mut self, path: &Path, stamp: (u64, u128), manifest: &Manifest) {
        let key = path.to_string_lossy().into_owned();
        self.entries.retain(|(p, _, _)| *p != key);
        self.entries.push((key.clone(), stamp, manifest.clone()));
        self.used.insert(key);
        self.changed = true;
    }

    /// Writes it back, without entries of files no longer there.
    fn save(mut self) {
        let before = self.entries.len();
        let used = std::mem::take(&mut self.used);
        self.entries.retain(|(p, _, _)| used.contains(p) || Path::new(p).exists());
        let Some(file) = &self.file else { return };
        if !self.changed && self.entries.len() == before {
            return;
        }
        let mut out = String::from("{\"entries\":[");
        for (i, (path, (size, time), m)) in self.entries.iter().enumerate() {
            if i > 0 { out.push(','); }
            out.push_str("{\"path\":");
            json::write_string(&mut out, path);
            out.push_str(&format!(",\"size\":{size},\"modified\":\"{time}\",\"manifest\":"));
            out.push_str(&m.write_json());
            out.push('}');
        }
        out.push_str("]}");
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let temp = file.with_extension("json.tmp");
        if fs::write(&temp, out).is_ok() && fs::rename(&temp, file).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use xcmd_protocol::Response;

    fn hello(line: &str) -> PluginInfo {
        match Response::from_line(line).unwrap() {
            Response::Hello { info, .. } => *info,
            other => panic!("{other:?}"),
        }
    }

    fn local() -> (Manifest, Vec<(String, Launch)>) {
        let m = Manifest::parse(r#"{"manifest":1,"id":"local","name":"Local files","contributes":[
            {"type":"executable","id":"files","path":"xcmd","roles":["filesystem"],"name":"Local files"}]}"#).unwrap();
        (m, vec![("files".into(), Launch::BuiltIn(vec!["--plugin".into(), "local".into()]))])
    }

    fn write_exe(path: &Path) {
        fs::write(path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn loose_name(id: &str) -> String {
        format!("{LOOSE_PREFIX}{id}{}", std::env::consts::EXE_SUFFIX)
    }

    #[test]
    fn finds_every_source_and_the_first_key_wins() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("bin");
        fs::create_dir_all(&exe_dir).unwrap();
        write_exe(&exe_dir.join(loose_name("zip")));
        write_exe(&exe_dir.join(loose_name("ftp")));
        fs::write(exe_dir.join(format!("{LOOSE_PREFIX}zip.d")), b"deps").unwrap();
        let installed = root.path().join("plugins");
        let archives = installed.join("archives").join("1.0");
        fs::create_dir_all(&archives).unwrap();
        fs::write(installed.join("archives").join("current.json"), r#"{"version":"1.0"}"#).unwrap();
        fs::write(archives.join("plugin.json"), r#"{"manifest":1,"id":"archives","name":"Archives","contributes":[
            {"type":"executable","id":"zip","path":"bin/zip","roles":["container"],"match":{"extensions":["zip"]}},
            {"type":"executable","id":"tar","path":"bin/tar","roles":["container"],"match":{"extensions":["tar"]}}]}"#).unwrap();
        let script = root.path().join("listdir");
        fs::create_dir_all(&script).unwrap();
        fs::write(script.join("plugin.json"), r#"{"manifest":1,"id":"listdir","contributes":[
            {"type":"executable","id":"files","path":"listdir.py","interpreter":["python3","-u"],"roles":["filesystem"],"name":"List dir"}]}"#).unwrap();
        let sources = Sources {
            exe_dir: Some(exe_dir.clone()),
            plugin_path: vec![script.clone()],
            installed: Some(installed),
            cache_file: Some(root.path().join("cache").join("plugins.json")),
            built_in: vec![local()],
        };
        let asked = Cell::new(0);
        let probe = |launch: &Launch| {
            asked.set(asked.get() + 1);
            let file = launch.file().unwrap().file_name().unwrap().to_string_lossy().into_owned();
            Ok(if file.contains("zip") {
                hello(r#"{"id":0,"type":"hello","name":"ZIP","package":"archives","contribution":"zip","container":{"extensions":["zip"]}}"#)
            } else {
                hello(r#"{"id":0,"type":"hello","name":"FTP"}"#)
            })
        };
        let registry = Registry::discover_in(&sources, &probe);
        assert_eq!(asked.get(), 2, "the .d file is no plugin");
        let keys: Vec<_> = registry.entries.iter().map(|e| (e.key.as_str(), e.origin)).collect();
        assert_eq!(keys, [
            ("ftp.files", Origin::Loose),
            ("archives.zip", Origin::Loose),
            ("listdir.files", Origin::PluginPath),
            ("archives.tar", Origin::Installed),
            ("local.files", Origin::BuiltIn),
        ]);
        assert_eq!(registry.overridden, [("archives.zip".to_owned(), Origin::Installed)]);
        let Launch::Program { program, args } = &registry.entry("listdir.files").unwrap().launch else { panic!() };
        assert_eq!(program, Path::new("python3"));
        assert_eq!(args, &[OsString::from("-u"), script.join("listdir.py").into_os_string()]);
        let Launch::Program { program, .. } = &registry.entry("archives.tar").unwrap().launch else { panic!() };
        assert!(program.ends_with(Path::new("bin").join(format!("tar{}", std::env::consts::EXE_SUFFIX))));
        assert_eq!(registry.serving(manifest::role::CONTAINER).count(), 2);

        // Asked again only when a file changes.
        let again = Registry::discover_in(&sources, &probe);
        assert_eq!(asked.get(), 2);
        assert_eq!(again.entries.len(), registry.entries.len());
        fs::write(exe_dir.join(loose_name("ftp")), b"rebuilt").unwrap();
        Registry::discover_in(&sources, &probe);
        assert_eq!(asked.get(), 3);
    }

    #[test]
    fn a_source_folder_uses_executables_next_to_xcmd() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("bin");
        fs::create_dir_all(&exe_dir).unwrap();
        let built = exe_dir.join(format!("xcmd-plugin-sftp{}", std::env::consts::EXE_SUFFIX));
        let exe = Executable { path: "bin/xcmd-plugin-sftp".into(), roles: vec!["filesystem".into()], ..Default::default() };
        let source = root.path().join("crate");
        assert_eq!(resolve(&source, &exe, Some(&exe_dir)), Launch::Program { program: built, args: Vec::new() });
    }

    #[test]
    fn unreadable_packages_are_reported_not_fatal() {
        let root = tempfile::tempdir().unwrap();
        let bad = root.path().join("bad");
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join("plugin.json"), "{").unwrap();
        let sources = Sources { exe_dir: None, plugin_path: vec![bad], installed: None, cache_file: None, built_in: vec![local()] };
        let registry = Registry::discover_in(&sources, &|_: &Launch| Err(io::Error::other("no")));
        assert_eq!(registry.entries.len(), 1);
        assert_eq!(registry.problems.len(), 1);
    }
}
