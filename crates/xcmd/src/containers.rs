//! Container providers (archive plugins): what they open and create, as
//! the plugin registry knows it from their manifests, without starting
//! them; the one chosen for a file is started with the file's snapshot.

use std::io;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use xcmd_core::registry::{Launch, Registry};
use xcmd_protocol::manifest::role;
use xcmd_protocol::{ContainerRules, PluginInfo};

struct Provider {
    key: String,
    launch: Launch,
    rules: ContainerRules,
    /// Its package's version, if it says.
    version: Option<String>,
    /// Its name, and whether it can only read (no operation that changes
    /// anything), as known from a mount that started it (None: not yet).
    name: String,
    read_only: Option<bool>,
}

impl Provider {
    /// What to call it in a message: the standalone plugin's file name
    /// (`xcmd-plugin-zip`), else its key, with its version.
    fn label(&self) -> String {
        let name = match self.launch.file().and_then(|f| f.file_stem()) {
            Some(stem) => stem.to_string_lossy().into_owned(),
            None => self.key.clone(),
        };
        match &self.version {
            Some(version) => format!("{name} {version}"),
            None => name,
        }
    }

    fn command(&self) -> io::Result<Command> {
        #[allow(unused_mut)]
        let mut command = self.launch.command()?;
        #[cfg(test)]
        if ["zip", "tar", "gz"].contains(&short(&self.key)) {
            command.env("XCMD_TEST_PLUGIN", format!("{}-fixture", short(&self.key)));
        }
        Ok(command)
    }
}

/// The plugins found, and why any of them couldn't be used (key, message).
type Found = (Vec<Provider>, Vec<(String, String)>);

static REGISTRY: Mutex<Option<Arc<Registry>>> = Mutex::new(None);

/// The plugins xcmd found (set once the app has looked).
pub fn set_registry(registry: Arc<Registry>) {
    if let Ok(mut slot) = REGISTRY.lock() {
        *slot = Some(registry);
    }
    inspect_again();
}

#[cfg(not(test))]
fn registry() -> Arc<Registry> {
    REGISTRY.lock().ok().and_then(|r| r.clone()).unwrap_or_default()
}

/// In tests: ZIP, TAR and gzip, played by the test binary's fixture.
#[cfg(test)]
fn registry() -> Arc<Registry> {
    use xcmd_core::registry::{Entry, Origin, Package};
    use xcmd_protocol::manifest::{Executable, Manifest};
    static FIXTURES: std::sync::OnceLock<Arc<Registry>> = std::sync::OnceLock::new();
    FIXTURES.get_or_init(|| {
        let exe = std::env::current_exe().expect("test binary");
        let entry = |id: &str, info: PluginInfo| {
            let mut e = Executable::from_hello(&info);
            e.path = "xcmd".into();
            Entry {
                key: format!("archives.{id}"),
                package: 0,
                exe: e,
                launch: Launch::Program {
                    program: exe.clone(),
                    args: ["--exact", "app::key_tests::plugin_fixture", "--nocapture", "--"].map(Into::into).into(),
                },
                origin: Origin::BuiltIn,
            }
        };
        Arc::new(Registry {
            packages: vec![Package { manifest: Manifest::parse(r#"{"manifest":1,"id":"archives","name":"Archives"}"#).unwrap(), dir: None, origin: Origin::BuiltIn }],
            entries: vec![
                entry("gz", xcmd_plugin_gz::plugin_info()),
                entry("tar", xcmd_plugin_tar::plugin_info()),
                entry("zip", xcmd_plugin_zip::plugin_info()),
            ],
            ..Default::default()
        })
    }).clone()
}

/// The container providers the registry knows, with what their manifests
/// say, not the ones turned off; and why any of them can't be used.
fn providers(_cancelled: &AtomicBool) -> io::Result<Found> {
    let registry = registry();
    let mut providers = Vec::new();
    let mut failures = Vec::new();
    for entry in registry.serving(role::CONTAINER) {
        // Not the ones turned off in Settings → Plugins.
        if is_disabled(&entry.key) {
            continue;
        }
        match entry.exe.container.clone().filter(ContainerRules::is_valid) {
            Some(rules) => providers.push(Provider {
                key: entry.key.clone(),
                launch: entry.launch.clone(),
                rules,
                version: registry.package_of(entry).manifest.version.clone(),
                name: entry.exe.name.clone().unwrap_or_else(|| entry.key.clone()),
                read_only: observed(&entry.key),
            }),
            None => failures.push((entry.key.clone(), format!("Container plugin {} has no valid rules", entry.key))),
        }
    }
    providers.sort_by(|a, b| a.key.cmp(&b.key));
    Ok((providers, failures))
}

static OBSERVED: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

/// What a provider said when a mount started it: whether it can only read.
pub fn observe(key: &str, info: &PluginInfo) {
    let read_only = !info.ops.iter().any(|o| changes(o));
    if let Ok(mut seen) = OBSERVED.lock() {
        seen.retain(|(k, _)| k != key);
        seen.push((key.to_owned(), read_only));
    }
}

fn observed(key: &str) -> Option<bool> {
    OBSERVED.lock().ok()?.iter().find(|(k, _)| k == key).map(|(_, r)| *r)
}
/// The archive plugins xcmd comes with, by key.
pub const BUNDLED: [&str; 10] = [
    "archives.7z", "archives.bz2", "archives.gz", "archives.iso", "archives.rar", "archives.tar", "archives.vhdx", "archives.xz",
    "archives.zip", "archives.zst",
];

/// A key's contribution id (`zip` of `archives.zip`).
fn short(key: &str) -> &str {
    key.rsplit_once('.').map_or(key, |(_, c)| c)
}

/// Is `key` one of the archive plugins' (as they are known so far)?
pub fn is_container_key(key: &str) -> bool {
    BUNDLED.contains(&key)
        || INSPECTED.lock().ok().and_then(|i| i.clone()).is_some_and(|found| found.iter().any(|i| i.key == key))
}

/// Is plugin `key` turned off: it, or its whole package?
fn is_disabled(key: &str) -> bool {
    let package = key.split_once('.').map(|(p, _)| p);
    disabled().iter().any(|k| k == key || Some(k.as_str()) == package)
}

static DISABLED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The plugins turned off in Settings → Plugins (by key): never asked,
/// started, or offered for archives.
pub fn set_disabled(keys: &[String]) {
    if let Ok(mut off) = DISABLED.lock() {
        *off = keys.to_vec();
    }
}

fn disabled() -> Vec<String> {
    DISABLED.lock().map(|off| off.clone()).unwrap_or_default()
}

/// A bundled archive plugin's name, for one that isn't asked (turned off).
pub fn bundled_name(key: &str) -> String {
    match short(key) {
        "7z" => "7z archive".into(),
        "bz2" => "bzip2 stream".into(),
        "gz" => "Gzip stream".into(),
        "iso" => "Disc image".into(),
        "vhdx" => "VHDX disk image".into(),
        "rar" => "RAR archive".into(),
        "tar" => "TAR archive".into(),
        "xz" => "XZ stream".into(),
        "zip" => "ZIP archive".into(),
        "zst" => "Zstandard stream".into(),
        _ => key.to_owned(),
    }
}

/// Finds standalone container-capable plugins and the bundled ZIP provider.
pub fn find(name: &str, prefix: &[u8], cancelled: &AtomicBool) -> io::Result<(String, Command)> {
    let (providers, failures) = providers(cancelled)?;
    let provider = choose(&providers, name, prefix).map_err(|error| {
        if error.kind() == io::ErrorKind::Unsupported && !failures.is_empty() {
            let messages: Vec<&str> = failures.iter().map(|(_, m)| m.as_str()).collect();
            io::Error::new(error.kind(), format!("{error}; {}", messages.join("; ")))
        } else if error.kind() == io::ErrorKind::Unsupported && !disabled().is_empty() {
            io::Error::new(error.kind(), format!("{error} (some archive plugins are disabled in Settings → Plugins)"))
        } else {
            error
        }
    })?;
    let mut command = provider.command()?;
    command.env("XCMD_CONTAINER_NAME", name);
    Ok((provider.key.clone(), command))
}

/// Finds the provider that creates archives named `name` (by the longest
/// extension a provider advertises in `container.create`), to be started
/// on an empty snapshot. Also returns the levels it accepts.
pub fn find_creator(name: &str, cancelled: &AtomicBool) -> io::Result<(String, Command, Vec<String>)> {
    let (providers, _) = providers(cancelled)?;
    let provider = choose_creator(&providers, name)?;
    let mut command = provider.command()?;
    command.env("XCMD_CONTAINER_NAME", name);
    let levels = provider.rules.create.as_ref().map(|create| create.levels.clone()).unwrap_or_default();
    Ok((provider.key.clone(), command, levels))
}

/// A kind of archive a plugin can create (`container.create`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    /// Its extension, without the dot (`tar.gz`).
    pub extension: String,
    /// The compression levels it accepts; empty: none.
    pub levels: Vec<String>,
    /// It holds exactly one file.
    pub one_file: bool,
}

/// The kinds of archive the plugins can create: those of several files,
/// then those of one, each by extension. An extension two plugins create
/// is listed once.
pub fn formats(cancelled: &AtomicBool) -> io::Result<Vec<Format>> {
    let (providers, _) = providers(cancelled)?;
    Ok(formats_of(&providers))
}

fn formats_of(providers: &[Provider]) -> Vec<Format> {
    let mut formats: Vec<Format> = Vec::new();
    for create in providers.iter().filter_map(|p| p.rules.create.as_ref()) {
        for extension in &create.extensions {
            let extension = extension.to_ascii_lowercase();
            if extension.is_empty() || formats.iter().any(|f| f.extension == extension) {
                continue;
            }
            formats.push(Format {
                one_file: create.one_file.iter().any(|one| one.eq_ignore_ascii_case(&extension)),
                levels: create.levels.clone(),
                extension,
            });
        }
    }
    formats.sort_by(|a, b| (a.one_file, &a.extension).cmp(&(b.one_file, &b.extension)));
    formats
}

fn choose_creator<'a>(providers: &'a [Provider], name: &str) -> io::Result<&'a Provider> {
    let candidates: Vec<(&Provider, usize)> = providers
        .iter()
        .filter_map(|p| Some((p, p.rules.create.as_ref()?.extension_of(name)?.len())))
        .collect();
    let longest = candidates.iter().map(|(_, len)| *len).max();
    let best: Vec<_> = candidates.iter().filter(|(_, len)| Some(*len) == longest).map(|(p, _)| *p).collect();
    match best.as_slice() {
        [provider] => Ok(provider),
        // A plugin opens these but can't make them: an older version.
        [] => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            match providers.iter().find(|p| p.rules.matches_name(name)) {
                Some(opener) => format!(
                    "The plugin for these archives ({}) can't create them",
                    opener.label()
                ),
                None => "No plugin creates archives of this kind".to_owned(),
            },
        )),
        _ => Err(io::Error::other(format!(
            "Several plugins create archives of this kind: {}",
            best.iter().map(|p| p.key.as_str()).collect::<Vec<_>>().join(", ")
        ))),
    }
}

static DESCRIBED: Mutex<Vec<(String, Arc<PluginInfo>)>> = Mutex::new(Vec::new());

/// What archive plugin `key` says about itself in `hello` (its columns,
/// for Settings → Columns): it is started once, without an archive, as
/// the protocol allows, when the user asks for them; then kept.
pub fn describe(key: &str) -> Option<Arc<PluginInfo>> {
    if let Some(known) = DESCRIBED.lock().ok()?.iter().find(|(k, _)| k == key) {
        return Some(known.1.clone());
    }
    let entry = registry().entry(key)?.clone();
    let rules = entry.exe.container.clone()?;
    let provider = Provider { key: key.to_owned(), launch: entry.launch, rules, version: None, name: String::new(), read_only: None };
    let host = xcmd_core::host::PluginHost::spawn(provider.command().ok()?, Arc::new(|| {})).ok()?;
    let info = Arc::new(host.info.clone());
    observe(key, &info);
    if let Ok(mut known) = DESCRIBED.lock() {
        known.push((key.to_owned(), info.clone()));
    }
    Some(info)
}

/// The archive plugins (not turned off), by key and name.
pub fn keys_and_names() -> Vec<(String, String)> {
    inspected().map(|found| found.iter().filter_map(|i| Some((i.key.clone(), i.result.as_ref().ok()?.name.clone()))).collect()).unwrap_or_default()
}

/// Does an archive plugin (not turned off) open files named `name`, by
/// their extension?
pub fn opens_name(name: &str) -> bool {
    inspected().is_some_and(|found| found.iter().any(|i| i.rules.as_ref().is_some_and(|r| r.matches_name(name))))
}

/// Whether operation `name` changes anything (a plugin with none of these
/// is read only).
pub fn changes(name: &str) -> bool {
    use xcmd_protocol::op;
    [op::WRITE, op::CONTAINER_REWRITE, op::MKDIR, op::RENAME, op::RENAMES, op::DELETE, op::TRASH, op::COPY, op::MOVE]
        .contains(&name)
}

/// An archive plugin as Settings lists it: its key, and what it reported
/// (`Ok`) or why it couldn't be asked (`Err`).
#[derive(Clone, Debug)]
pub struct Inspected {
    pub key: String,
    pub result: Result<About, String>,
    /// What it opens (for the viewer, which finds compressed content by its
    /// first bytes without starting them all).
    rules: Option<ContainerRules>,
}

/// What an archive plugin reported about itself.
#[derive(Clone, Debug)]
pub struct About {
    pub name: String,
    pub version: Option<String>,
    /// None: not known until one of its archives has been opened.
    pub read_only: Option<bool>,
}

static INSPECTED: Mutex<Option<Arc<Vec<Inspected>>>> = Mutex::new(None);

/// The archive plugins, as their manifests describe them (none is started
/// to ask); always known (`Some`).
pub fn inspected() -> Option<Arc<Vec<Inspected>>> {
    if let Some(found) = INSPECTED.lock().ok()?.clone() {
        return Some(found);
    }
    let found = match providers(&AtomicBool::new(false)) {
        Ok((providers, failures)) => {
            let mut all: Vec<Inspected> = providers
                .into_iter()
                .map(|p| Inspected {
                    key: p.key,
                    result: Ok(About { name: p.name, version: p.version, read_only: p.read_only }),
                    rules: Some(p.rules),
                })
                .chain(failures.into_iter().map(|(key, message)| Inspected { key, result: Err(message), rules: None }))
                .collect();
            all.sort_by(|a, b| a.key.cmp(&b.key));
            all
        }
        Err(error) => vec![Inspected { key: "archives".into(), result: Err(error.to_string()), rules: None }],
    };
    let found = Arc::new(found);
    if let Ok(mut slot) = INSPECTED.lock() {
        *slot = Some(found.clone());
    }
    Some(found)
}

/// The archive plugin whose signature `prefix` (a file's first bytes)
/// has, as [`inspected`] knows them: its key, its name, and whether its
/// files hold one file each (a compressed stream: gzip, xz); started with
/// `XCMD_CONTAINER_NAME` set to `name`. None: none has it (or the plugins
/// haven't answered yet), or more than one.
pub fn sniff(prefix: &[u8], name: &str) -> Option<Sniffed> {
    let inspected = inspected()?;
    let mut found = inspected.iter().filter(|i| i.rules.as_ref().is_some_and(|r| r.matches_content(prefix)));
    let plugin = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let rules = plugin.rules.as_ref()?;
    let entry = registry().entry(&plugin.key)?.clone();
    let mut command = Provider { key: plugin.key.clone(), launch: entry.launch, rules: rules.clone(), version: None, name: String::new(), read_only: None }
        .command().ok()?;
    command.env("XCMD_CONTAINER_NAME", name);
    let one_file = rules.create.as_ref().is_some_and(|c| !c.one_file.is_empty());
    let label = plugin.result.as_ref().map_or_else(|_| plugin.key.clone(), |a| a.name.clone());
    Some(Sniffed { name: label, one_file, command })
}

/// What [`sniff`] found.
pub struct Sniffed {
    /// The plugin's name (`gzip`).
    pub name: String,
    pub one_file: bool,
    pub command: Command,
}

/// Forgets what is known of the archive plugins: the next [`inspected`]
/// reads it again (after plugins were turned on or off, or found again).
pub fn inspect_again() {
    if let Ok(mut slot) = INSPECTED.lock() {
        *slot = None;
    }
}

fn choose<'a>(providers: &'a [Provider], name: &str, prefix: &[u8]) -> io::Result<&'a Provider> {
    let by_content: Vec<_> = providers
        .iter()
        .filter(|p| p.rules.matches_content(prefix))
        .collect();
    let by_name: Vec<_> = providers
        .iter()
        .filter(|p| p.rules.matches_name(name))
        .collect();
    let matches = if by_content.is_empty() {
        &by_name
    } else {
        &by_content
    };
    match matches.as_slice() {
        [provider] => Ok(provider),
        [] => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "No container plugin recognizes this file",
        )),
        _ => Err(io::Error::other(format!(
            "Multiple container plugins recognize this file: {}",
            matches
                .iter()
                .map(|provider| provider.key.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(key: &str, ext: &str, prefix: &str) -> Provider {
        Provider {
            key: key.into(),
            launch: Launch::BuiltIn(Vec::new()),
            version: None,
            name: key.into(),
            read_only: None,
            rules: ContainerRules {
                extensions: vec![ext.into()],
                signatures: vec![xcmd_protocol::ContainerSignature { offset: 0, bytes: prefix.into() }],
                create: None,
            },
        }
    }

    #[test]
    fn creator_is_chosen_by_longest_created_extension() {
        let creating = |key: &str, exts: &[&str]| {
            let mut p = provider(key, "x", "aa");
            p.rules.create = Some(xcmd_protocol::ContainerCreate {
                extensions: exts.iter().map(|e| (*e).to_owned()).collect(),
                levels: vec!["normal".into()],
                one_file: Vec::new(),
            });
            p
        };
        let providers = vec![creating("zip", &["zip"]), creating("gz", &["gz", "tar.gz"]), creating("tar", &["tar"]), provider("rar", "rar", "52")];
        assert_eq!(choose_creator(&providers, "a.ZIP").unwrap().key, "zip");
        assert_eq!(choose_creator(&providers, "a.tar.gz").unwrap().key, "gz");
        assert_eq!(choose_creator(&providers, "a.tar").unwrap().key, "tar");
        let error = choose_creator(&providers, "a.rar").err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), "The plugin for these archives (rar) can't create them");
        let mut versioned = provider("rar", "rar", "52");
        versioned.version = Some("1.4.2".into());
        let error = choose_creator(&[versioned], "a.rar").err().unwrap();
        assert_eq!(error.to_string(), "The plugin for these archives (rar 1.4.2) can't create them");
        let error = choose_creator(&providers, "a.cab").err().unwrap();
        assert_eq!(error.to_string(), "No plugin creates archives of this kind");
        assert!(choose_creator(&providers, ".zip").is_err());
        let twice = vec![creating("one", &["zip"]), creating("two", &["zip"])];
        assert!(choose_creator(&twice, "a.zip").is_err());
    }

    #[test]
    fn lists_formats_of_several_files_then_of_one() {
        let creating = |key: &str, exts: &[&str], one: &[&str], levels: &[&str]| {
            let mut p = provider(key, "x", "aa");
            p.rules.create = Some(xcmd_protocol::ContainerCreate {
                extensions: exts.iter().map(|e| (*e).to_owned()).collect(),
                levels: levels.iter().map(|l| (*l).to_owned()).collect(),
                one_file: one.iter().map(|e| (*e).to_owned()).collect(),
            });
            p
        };
        let providers = vec![
            creating("gz", &["tar.gz", "gz"], &["gz"], &["fast", "normal", "best"]),
            creating("tar", &["tar"], &[], &[]),
            creating("xz", &["tar.xz", "xz"], &["xz"], &["fast", "normal", "best"]),
            creating("zip", &["zip"], &[], &["store", "fast", "normal", "best"]),
            creating("other", &["ZIP"], &[], &[]),
            provider("rar", "rar", "52"),
        ];
        let formats = formats_of(&providers);
        let names: Vec<(&str, bool)> = formats.iter().map(|f| (f.extension.as_str(), f.one_file)).collect();
        assert_eq!(names, [("tar", false), ("tar.gz", false), ("tar.xz", false), ("zip", false), ("gz", true), ("xz", true)]);
        assert_eq!(formats[3].levels.len(), 4, "the first plugin's ZIP");
        assert!(formats[0].levels.is_empty());
    }

    #[test]
    fn content_wins_over_extension_and_ambiguous_matches_fail() {
        let providers = vec![
            provider("first", "arc", "aabb"),
            provider("second", "other", "ccdd"),
        ];
        assert_eq!(
            choose(&providers, "file.ARC", &[0xaa, 0xbb]).unwrap().key,
            "first"
        );
        assert_eq!(
            choose(&providers, "file.arc", &[0xcc, 0xdd]).unwrap().key,
            "second"
        );
        assert_eq!(
            choose(&providers, "file.arc", &[1, 2]).unwrap().key,
            "first"
        );
        assert!(choose(&providers, "file.bin", &[1, 2]).is_err());
        let duplicate = vec![
            provider("first", "arc", "aabb"),
            provider("second", "arc", "aabb"),
        ];
        assert!(choose(&duplicate, "file.arc", &[0xaa, 0xbb]).is_err());
    }

    #[test]
    fn tar_signature_selects_provider_without_extension() {
        let tar = Provider {
            key: "tar".into(),
            launch: Launch::BuiltIn(Vec::new()),
            version: None,
            name: "tar".into(),
            read_only: None,
            rules: xcmd_plugin_tar::plugin_info().container.unwrap(),
        };
        let zip = provider("zip", "zip", "504b0304");
        let providers = vec![tar, zip];
        for header in [tar::Header::new_ustar(), tar::Header::new_gnu()] {
            assert_eq!(choose(&providers, "archive.bin", header.as_bytes()).unwrap().key, "tar");
            assert_eq!(choose(&providers, "archive.zip", header.as_bytes()).unwrap().key, "tar");
            assert!(choose(&providers, "archive.bin", &header.as_bytes()[..262]).is_err());
        }
        assert_eq!(choose(&providers, "old.tar", &[0; 512]).unwrap().key, "tar");
    }

    #[test]
    fn rar_signatures_select_provider_without_extension() {
        let rar = Provider {
            key: "rar".into(),
            launch: Launch::BuiltIn(Vec::new()),
            version: None,
            name: "rar".into(),
            read_only: None,
            rules: xcmd_plugin_rar::plugin_info().container.unwrap(),
        };
        let zip = provider("zip", "zip", "504b0304");
        let providers = vec![rar, zip];
        for signature in [&b"RE~^"[..], &b"Rar!\x1a\x07\x00"[..], &b"Rar!\x1a\x07\x01\x00"[..]] {
            assert_eq!(choose(&providers, "archive.zip", signature).unwrap().key, "rar");
        }
    }
}
