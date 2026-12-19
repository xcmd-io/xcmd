//! Discover container providers and match their advertised file rules.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use xcmd_core::host::PluginHost;
use xcmd_protocol::ContainerRules;

struct Provider {
    key: String,
    executable: PathBuf,
    args: Vec<String>,
    rules: ContainerRules,
    /// The version it reported in `hello`, if any.
    version: Option<String>,
    /// Its name, and whether it can only read (no operation that changes
    /// anything), as it reported them.
    name: String,
    read_only: bool,
}

impl Provider {
    /// What to call it in a message: the standalone plugin's file name
    /// (`xcmd-plugin-zip`), else its key, with the version it reported.
    fn label(&self) -> String {
        let name = match self.executable.file_stem() {
            Some(stem) if self.args.is_empty() => stem.to_string_lossy().into_owned(),
            _ => self.key.clone(),
        };
        match &self.version {
            Some(version) => format!("{name} {version}"),
            None => name,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command.args(&self.args);
        #[cfg(test)]
        if ["zip", "tar", "gz"].contains(&short(&self.key)) {
            command.env("XCMD_TEST_PLUGIN", format!("{}-fixture", short(&self.key)));
        }
        command
    }
}

/// The plugins found, and why any of them couldn't be asked (key, message).
type Found = (Vec<Provider>, Vec<(String, String)>);

/// The bundled container providers (or their standalone overrides) and
/// standalone container-capable plugins, with what they advertise; and
/// why any of them couldn't be asked.
fn providers(cancelled: &AtomicBool) -> io::Result<Found> {
    let exe = std::env::current_exe()?;
    let directory = exe
        .parent()
        .ok_or_else(|| io::Error::other("Cannot find plugin directory"))?;
    #[cfg(not(test))]
    let mut commands: Vec<_> = ["zip", "tar", "gz", "xz", "7z", "rar"].into_iter().map(|key| {
        let standalone = directory.join(format!("xcmd-plugin-{key}{}", std::env::consts::EXE_SUFFIX));
        if standalone.is_file() {
            (format!("archives.{key}"), standalone, Vec::new())
        } else {
            (format!("archives.{key}"), exe.clone(), vec!["--plugin".into(), key.into()])
        }
    }).collect();
    #[cfg(test)]
    let mut commands: Vec<_> = {
        ["zip", "tar", "gz"].into_iter().map(|key| (
            format!("archives.{key}"),
            exe.clone(),
            vec![
                "--exact".into(),
                "app::key_tests::plugin_fixture".into(),
                "--nocapture".into(),
                "--".into(),
            ],
        )).collect()
    };
    commands.extend(standalone_providers(directory)?);
    // Not the ones turned off in Settings → Plugins.
    commands.retain(|(key, ..)| !is_disabled(key));
    commands.sort_by(|a, b| a.0.cmp(&b.0));
    discover(commands, cancelled)
}

/// The archive plugins xcmd comes with, by key.
pub const BUNDLED: [&str; 6] = ["archives.7z", "archives.gz", "archives.rar", "archives.tar", "archives.xz", "archives.zip"];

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

static DISABLED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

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
        "gz" => "Gzip stream".into(),
        "rar" => "RAR archive".into(),
        "tar" => "TAR archive".into(),
        "xz" => "XZ stream".into(),
        "zip" => "ZIP archive".into(),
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
    let mut command = provider.command();
    command.env("XCMD_CONTAINER_NAME", name);
    Ok((provider.key.clone(), command))
}

/// Finds the provider that creates archives named `name` (by the longest
/// extension a provider advertises in `container.create`), to be started
/// on an empty snapshot. Also returns the levels it accepts.
pub fn find_creator(name: &str, cancelled: &AtomicBool) -> io::Result<(String, Command, Vec<String>)> {
    let (providers, _) = providers(cancelled)?;
    let provider = choose_creator(&providers, name)?;
    let mut command = provider.command();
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

fn discover(
    commands: Vec<(String, PathBuf, Vec<String>)>,
    cancelled: &AtomicBool,
) -> io::Result<Found> {
    let mut providers = Vec::new();
    let mut failures = Vec::new();
    for (key, executable, args) in commands {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Mount cancelled"));
        }
        let mut command = Command::new(&executable);
        command.args(&args);
        #[cfg(test)]
        if ["zip", "tar", "gz"].contains(&short(&key)) {
            command.env("XCMD_TEST_PLUGIN", format!("{}-fixture", short(&key)));
        }
        let host = match PluginHost::spawn_cancellable(command, Arc::new(|| {}), cancelled) {
            Ok(host) => host,
            Err(_) if cancelled.load(Ordering::Acquire) => {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Mount cancelled"));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                let message = format!("Cannot inspect plugin {key}: {error}");
                eprintln!("xcmd: {message}");
                failures.push((key, message));
                continue;
            }
        };
        let Some(rules) = host.info.container.clone() else {
            continue;
        };
        let version = host.info.version.clone();
        let name = host.info.name.clone();
        let read_only = !host.info.ops.iter().any(|o| changes(o));
        if !rules.is_valid() {
            return Err(io::Error::other(format!(
                "Container plugin {key} advertised invalid rules"
            )));
        }
        providers.push(Provider {
            key,
            executable,
            args,
            rules,
            version,
            name,
            read_only,
        });
    }
    Ok((providers, failures))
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
    /// What it opens, and how it is started (for the viewer, which finds
    /// compressed content by its first bytes without starting them all).
    rules: Option<ContainerRules>,
    command: Option<(PathBuf, Vec<String>)>,
}

/// What an archive plugin reported about itself.
#[derive(Clone, Debug)]
pub struct About {
    pub name: String,
    pub version: Option<String>,
    pub read_only: bool,
}

static INSPECTED: std::sync::Mutex<Option<Arc<Vec<Inspected>>>> = std::sync::Mutex::new(None);
static INSPECTING: AtomicBool = AtomicBool::new(false);

/// The archive plugins, each asked what it is (in the background, from the
/// first call, and again after [`inspect_again`]); `None` until they have
/// answered.
pub fn inspected() -> Option<Arc<Vec<Inspected>>> {
    if let Some(found) = INSPECTED.lock().ok()?.clone() {
        return Some(found);
    }
    if !INSPECTING.swap(true, Ordering::AcqRel) {
        std::thread::spawn(|| {
            let found = match providers(&AtomicBool::new(false)) {
                Ok((providers, failures)) => {
                    let mut all: Vec<Inspected> = providers
                        .into_iter()
                        .map(|p| Inspected {
                            key: p.key,
                            result: Ok(About { name: p.name, version: p.version, read_only: p.read_only }),
                            rules: Some(p.rules),
                            command: Some((p.executable, p.args)),
                        })
                        .chain(failures.into_iter().map(|(key, message)| Inspected { key, result: Err(message), rules: None, command: None }))
                        .collect();
                    all.sort_by(|a, b| a.key.cmp(&b.key));
                    all
                }
                Err(error) => vec![Inspected { key: "archives".into(), result: Err(error.to_string()), rules: None, command: None }],
            };
            if let Ok(mut slot) = INSPECTED.lock() {
                *slot = Some(Arc::new(found));
            }
            INSPECTING.store(false, Ordering::Release);
        });
    }
    None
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
    let (executable, args) = plugin.command.clone()?;
    let mut command = Command::new(executable);
    command.args(args);
    #[cfg(test)]
    command.env("XCMD_TEST_PLUGIN", format!("{}-fixture", short(&plugin.key)));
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

/// Forgets what the archive plugins said: the next [`inspected`] asks them
/// again (Settings' Check again, for one that failed).
pub fn inspect_again() {
    if let Ok(mut slot) = INSPECTED.lock() {
        *slot = None;
    }
}

fn standalone_providers(directory: &Path) -> io::Result<Vec<(String, PathBuf, Vec<String>)>> {
    let mut commands = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name();
        let Some(filename) = filename.to_str() else {
            continue;
        };
        let Some(stem) = filename.strip_suffix(std::env::consts::EXE_SUFFIX) else {
            continue;
        };
        let Some(key) = stem.strip_prefix("xcmd-plugin-") else {
            continue;
        };
        if key.is_empty() || key.contains('.') || ["zip", "tar", "gz", "xz", "7z", "rar"].contains(&key) {
            continue;
        }
        commands.push((format!("{key}.files"), entry.path(), Vec::new()));
    }
    Ok(commands)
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
            executable: PathBuf::from(key),
            args: Vec::new(),
            version: None,
            name: key.into(),
            read_only: false,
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
            executable: PathBuf::from("tar"),
            args: Vec::new(),
            version: None,
            name: "tar".into(),
            read_only: false,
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
            executable: PathBuf::from("rar"),
            args: Vec::new(),
            version: None,
            name: "rar".into(),
            read_only: false,
            rules: xcmd_plugin_rar::plugin_info().container.unwrap(),
        };
        let zip = provider("zip", "zip", "504b0304");
        let providers = vec![rar, zip];
        for signature in [&b"RE~^"[..], &b"Rar!\x1a\x07\x00"[..], &b"Rar!\x1a\x07\x01\x00"[..]] {
            assert_eq!(choose(&providers, "archive.zip", signature).unwrap().key, "rar");
        }
    }

    #[test]
    fn discovers_independent_container_plugins_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = format!("xcmd-plugin-example{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.path().join(&plugin), b"").unwrap();
        std::fs::write(dir.path().join(format!("xcmd-container-old{}", std::env::consts::EXE_SUFFIX)), b"").unwrap();
        std::fs::write(dir.path().join(format!("xcmd-plugin-zip{}", std::env::consts::EXE_SUFFIX)), b"").unwrap();
        let providers = standalone_providers(dir.path()).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].0, "example.files");
        assert_eq!(providers[0].1, dir.path().join(plugin));
    }

    #[test]
    fn plugin_probe_fixture() {
        use std::io::{BufRead, Write};
        let Some(mode) = std::env::args().skip_while(|arg| arg != "--").nth(1) else {
            return;
        };
        if mode == "fail" {
            return;
        }
        println!();
        for line in std::io::stdin().lock().lines() {
            let line = line.unwrap();
            if let Ok(xcmd_protocol::Request::Hello { id, .. }) = xcmd_protocol::Request::from_line(&line) {
                let mut info = xcmd_plugin_local::info();
                if mode == "container" {
                    info.container = xcmd_plugin_zip::plugin_info().container;
                } else if mode == "tar" {
                    info.container = xcmd_plugin_tar::plugin_info().container;
                } else if mode == "invalid" {
                    let mut rules = xcmd_plugin_tar::plugin_info().container.unwrap();
                    rules.signatures[0].offset = 4095;
                    info.container = Some(rules);
                }
                println!("{}", xcmd_protocol::Response::Hello { id, info: Box::new(info) }.to_line());
                std::io::stdout().flush().unwrap();
                return;
            }
        }
    }

    #[test]
    fn detects_capabilities_and_skips_failed_plugins() {
        let executable = std::env::current_exe().unwrap();
        let commands = ["ordinary", "fail", "container"].into_iter().map(|mode| {
            (
                mode.to_owned(),
                executable.clone(),
                vec!["--exact".into(), "containers::tests::plugin_probe_fixture".into(), "--nocapture".into(), "--".into(), mode.into()],
            )
        }).collect();
        let (providers, failures) = discover(commands, &AtomicBool::new(false)).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(choose(&providers, "archive.zip", b"").unwrap().key, "container");
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("fail"), "{failures:?}");
    }

    #[test]
    fn discovers_offset_signatures_and_rejects_out_of_range_rules() {
        let executable = std::env::current_exe().unwrap();
        let command = |mode: &str| (mode.to_owned(), executable.clone(),
            vec!["--exact".into(), "containers::tests::plugin_probe_fixture".into(), "--nocapture".into(), "--".into(), mode.into()]);
        let (providers, _) = discover(vec![command("tar")], &AtomicBool::new(false)).unwrap();
        assert_eq!(choose(&providers, "archive.bin", tar::Header::new_ustar().as_bytes()).unwrap().key, "tar");
        assert!(discover(vec![command("invalid")], &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn cancelled_discovery_does_not_skip_the_cancellation() {
        let commands = vec![("plugin".into(), std::env::current_exe().unwrap(), Vec::new())];
        let error = discover(commands, &AtomicBool::new(true)).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
