//! `xcmd-cli plugin package` and `xcmd-cli plugin check`: plugin packages
//! as CI ships them.
//!
//! A package's source is a folder with its `plugin.json` (the manifest as
//! shipped, without its version), and the scripts and data it names.
//! Executables are taken from the build's folder (`--bin`) by file name.
//! Packaging writes the package folder `<out>/<id>`, with the version set,
//! then runs each executable once and fails if its `hello` disagrees with
//! the manifest, so the manifest can't drift from the code.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use xcmd_core::registry::{self, Launch};
use xcmd_protocol::json::{self, Json};
use xcmd_protocol::manifest::{self, Kind, Manifest};
use xcmd_protocol::{PluginInfo, PROTOCOL_VERSION};

/// Starts an executable and reads its `hello` (tests give their own).
type Probe<'a> = &'a dyn Fn(&Launch) -> io::Result<PluginInfo>;

/// What `xcmd-cli plugin …` was asked to do.
pub fn run(args: &[std::ffi::OsString]) -> Result<(), String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    match args.first().map(String::as_str) {
        Some("check") if args.len() > 1 => {
            for source in &args[1..] {
                check(Path::new(source))?;
                println!("{source}: ok");
            }
            Ok(())
        }
        Some("package") => {
            let mut source = None;
            let (mut bin, mut out, mut version, mut licenses, mut run) = (None, None, None, None, true);
            let mut rest = args[1..].iter();
            while let Some(arg) = rest.next() {
                let mut value = || rest.next().cloned().ok_or_else(|| format!("{arg} needs a value"));
                match arg.as_str() {
                    "--bin" => bin = Some(PathBuf::from(value()?)),
                    "--out" => out = Some(PathBuf::from(value()?)),
                    "--version" => version = Some(value()?),
                    "--licenses" => licenses = Some(PathBuf::from(value()?)),
                    "--no-run" => run = false,
                    other if source.is_none() && !other.starts_with("--") => source = Some(PathBuf::from(other)),
                    other => return Err(format!("Unknown argument {other}")),
                }
            }
            let (Some(source), Some(bin), Some(out), Some(version)) = (source, bin, out, version) else {
                return Err(USAGE.into());
            };
            let probe: Option<Probe> = run.then_some(&registry::probe);
            let dir = package(&source, &bin, &out, &version, licenses.as_deref(), probe)?;
            println!("{}", dir.display());
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

pub const USAGE: &str = "Usage:\n  xcmd-cli plugin check <source folder>...\n  \
    xcmd-cli plugin package <source folder> --bin <build folder> --out <folder> --version <version> [--licenses <file>] [--no-run]";

fn read_source(source: &Path) -> Result<(Json, Manifest), String> {
    let path = source.join(manifest::FILE_NAME);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let raw = json::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let manifest = Manifest::from_json(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((raw, manifest))
}

/// A path of the manifest (with `/`) under `dir`.
fn under(dir: &Path, path: &str) -> PathBuf {
    path.split('/').fold(dir.to_path_buf(), |p, part| p.join(part))
}

fn with_exe_suffix(path: PathBuf) -> PathBuf {
    let mut name = path.file_name().map(std::ffi::OsString::from).unwrap_or_default();
    name.push(std::env::consts::EXE_SUFFIX);
    path.with_file_name(name)
}

/// Checks a package's source: its manifest, and that the scripts and data
/// it names are there (executables are built, so not looked for).
pub fn check(source: &Path) -> Result<(), String> {
    let (_, manifest) = read_source(source)?;
    if !manifest.skipped.is_empty() {
        let kinds: Vec<_> = manifest.skipped.iter().map(|(id, ty)| format!("{id} ({ty})")).collect();
        return Err(format!("{}: contributions of unknown types: {}", source.display(), kinds.join(", ")));
    }
    for c in &manifest.contributions {
        let file = match &c.kind {
            Kind::Executable(e) if e.interpreter.is_empty() => continue,
            Kind::Executable(e) => &e.path,
            Kind::Grammar(g) => &g.path,
            Kind::Theme(t) => &t.path,
        };
        if !under(source, file).is_file() {
            return Err(format!("{}: contribution {:?} names {file}, which isn't there", source.display(), c.id));
        }
    }
    Ok(())
}

/// Makes package folder `<out>/<id>` from `source`, with executables from
/// `bin`, its manifest's version set to `version`, and `licenses` copied
/// in as THIRD-PARTY-LICENSES.txt. With `probe`, each executable is asked
/// for its `hello`, which must agree with the manifest.
pub fn package(source: &Path, bin: &Path, out: &Path, version: &str, licenses: Option<&Path>, probe: Option<Probe>) -> Result<PathBuf, String> {
    check(source)?;
    let (raw, manifest) = read_source(source)?;
    let dir = out.join(&manifest.id);
    if dir.exists() {
        return Err(format!("{} exists already", dir.display()));
    }
    let copy = |from: &Path, to: &Path| -> Result<(), String> {
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        fs::copy(from, to).map(|_| ()).map_err(|e| format!("cannot copy {}: {e}", from.display()))
    };
    let mut launches = Vec::new();
    for c in &manifest.contributions {
        match &c.kind {
            Kind::Executable(e) if e.interpreter.is_empty() => {
                let name = e.path.rsplit('/').next().unwrap_or(&e.path);
                let from = with_exe_suffix(bin.join(name));
                let to = with_exe_suffix(under(&dir, &e.path));
                copy(&from, &to)?;
                launches.push((manifest::key(&manifest.id, &c.id), e.clone(), Launch::Program { program: to, args: Vec::new() }));
            }
            Kind::Executable(e) => {
                let to = under(&dir, &e.path);
                copy(&under(source, &e.path), &to)?;
                let mut args: Vec<std::ffi::OsString> = e.interpreter[1..].iter().map(Into::into).collect();
                args.push(to.into_os_string());
                launches.push((manifest::key(&manifest.id, &c.id), e.clone(), Launch::Program { program: PathBuf::from(&e.interpreter[0]), args }));
            }
            Kind::Grammar(g) => copy(&under(source, &g.path), &under(&dir, &g.path))?,
            Kind::Theme(t) => copy(&under(source, &t.path), &under(&dir, &t.path))?,
        }
    }
    if let Some(licenses) = licenses {
        copy(licenses, &dir.join("THIRD-PARTY-LICENSES.txt"))?;
    }
    // The manifest as written, with its version (unknown members kept).
    let Json::Obj(mut members) = raw else { return Err("plugin.json isn't an object".into()) };
    members.retain(|(k, _)| k != "version");
    let at = members.iter().position(|(k, _)| k == "name").map_or(members.len(), |i| i + 1);
    members.insert(at, ("version".into(), Json::Str(version.to_owned())));
    let mut text = String::new();
    Json::Obj(members).write_to(&mut text);
    text.push('\n');
    fs::write(dir.join(manifest::FILE_NAME), text).map_err(|e| e.to_string())?;
    Manifest::parse(&fs::read_to_string(dir.join(manifest::FILE_NAME)).map_err(|e| e.to_string())?)
        .map_err(|e| format!("the packaged manifest: {e}"))?;
    if let Some(probe) = probe {
        let mut problems = Vec::new();
        for (key, exe, launch) in &launches {
            match probe(launch) {
                Ok(info) if info.protocol != PROTOCOL_VERSION => problems.push(format!("{key}: speaks protocol {}", info.protocol)),
                Ok(info) => problems.extend(exe.differences(key, &info).into_iter().map(|d| format!("{key}: {d}"))),
                Err(e) => problems.push(format!("{key}: cannot be asked for hello: {e}")),
            }
        }
        if !problems.is_empty() {
            return Err(format!("{} disagrees with its manifest:\n  {}", manifest.id, problems.join("\n  ")));
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::Response;

    fn hello(line: &str) -> PluginInfo {
        match Response::from_line(line).unwrap() {
            Response::Hello { info, .. } => *info,
            other => panic!("{other:?}"),
        }
    }

    fn source(dir: &Path) -> PathBuf {
        let source = dir.join("src");
        fs::create_dir_all(source.join("grammars")).unwrap();
        fs::write(source.join("plugin.json"), r#"{"manifest":1,"id":"demo","name":"Demo","future":1,"contributes":[
            {"type":"executable","id":"files","path":"bin/xcmd-plugin-demo","roles":["filesystem"],"name":"Demo"},
            {"type":"executable","id":"zip","path":"bin/xcmd-plugin-dzip","roles":["container"],"match":{"extensions":["dz"]}},
            {"type":"grammar","id":"ini","path":"grammars/ini.json","scope":"source.ini","files":["*.ini"]}]}"#).unwrap();
        fs::write(source.join("grammars").join("ini.json"), "{}").unwrap();
        source
    }

    #[test]
    fn packages_hold_what_the_manifest_names_with_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let source = source(dir.path());
        let bin = dir.path().join("target");
        fs::create_dir_all(&bin).unwrap();
        for name in ["xcmd-plugin-demo", "xcmd-plugin-dzip"] {
            fs::write(with_exe_suffix(bin.join(name)), name).unwrap();
        }
        let licenses = dir.path().join("licenses.txt");
        fs::write(&licenses, "MIT").unwrap();
        let out = dir.path().join("out");
        let agreeing = |launch: &Launch| Ok(match launch.file().unwrap().to_string_lossy().contains("dzip") {
            true => hello(r#"{"id":0,"type":"hello","package":"demo","contribution":"zip","container":{"extensions":["dz"]}}"#),
            false => hello(r#"{"id":0,"type":"hello","package":"demo","contribution":"files","roles":["filesystem"]}"#),
        });
        let made = package(&source, &bin, &out, "1.4.0", Some(&licenses), Some(&agreeing)).unwrap();
        assert_eq!(made, out.join("demo"));
        assert!(with_exe_suffix(made.join("bin").join("xcmd-plugin-dzip")).is_file());
        assert!(made.join("grammars").join("ini.json").is_file());
        assert_eq!(fs::read_to_string(made.join("THIRD-PARTY-LICENSES.txt")).unwrap(), "MIT");
        let text = fs::read_to_string(made.join("plugin.json")).unwrap();
        let shipped = Manifest::parse(&text).unwrap();
        assert_eq!(shipped.version.as_deref(), Some("1.4.0"));
        assert!(text.contains("\"future\":1"), "members it doesn't know are kept");

        // A provider whose hello disagrees fails the package.
        let disagreeing = |_: &Launch| Ok(hello(r#"{"id":0,"type":"hello","package":"other","container":{"extensions":["zz"]}}"#));
        let error = package(&source, &bin, &dir.path().join("out2"), "1.4.0", None, Some(&disagreeing)).unwrap_err();
        assert!(error.contains("demo.zip: hello names package \"other\""), "{error}");
        assert!(error.contains("container rules differ"), "{error}");
        assert!(package(&source, &bin, &out, "1.4.0", None, None).is_err(), "not over an existing package");
    }

    #[test]
    fn check_finds_missing_data_and_unknown_types() {
        let dir = tempfile::tempdir().unwrap();
        let source = source(dir.path());
        check(&source).unwrap();
        fs::remove_file(source.join("grammars").join("ini.json")).unwrap();
        assert!(check(&source).unwrap_err().contains("grammars/ini.json"));
    }

    /// Every package of this repository is well formed.
    #[test]
    fn the_repositorys_packages_check() {
        let packages = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("packages");
        let mut found = 0;
        for entry in fs::read_dir(&packages).unwrap() {
            let dir = entry.unwrap().path();
            check(&dir).unwrap_or_else(|e| panic!("{e}"));
            found += 1;
        }
        assert!(found >= 4, "archives, s3, sftp and mssql");
    }
}
