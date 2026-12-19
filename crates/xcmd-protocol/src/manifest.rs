//! Package manifests (`plugin.json`).
//!
//! A plugin is a **package**: a folder with a manifest listing its
//! **contributions** to xcmd's extension points. An `executable`
//! contribution is a program speaking the protocol, serving one or more
//! [`role`]s; a `grammar` or a `theme` is data, read when first needed.
//!
//! The manifest holds only what xcmd needs *before* an executable runs:
//! what to show for it (name, icon, static actions) and when to start it
//! (a container's `match` and `create`). Everything else comes from the
//! executable's live `hello`.
//!
//! A contribution is known by its long key, `<package>.<contribution>`
//! (`sftp.files`, `archives.zip`); package ids contain no dot, so a package
//! id and a long key can't be confused.

use crate::json::{self, Json};
use crate::{str_array, ContainerRules, ObjWriter, PluginInfo, RootAction};

/// The manifest format version this crate reads and writes.
pub const MANIFEST_VERSION: i64 = 1;

/// The file name of a package's manifest.
pub const FILE_NAME: &str = "plugin.json";

/// The package id reserved for the app's own sources (`xcmd.bookmarks`).
pub const APP_PACKAGE: &str = "xcmd";

/// The contribution id of a file system that names none (a loose
/// third-party executable).
pub const DEFAULT_CONTRIBUTION: &str = "files";

/// The roles an executable can serve: which protocol it speaks and how xcmd
/// starts it. Features within a role stay in `hello`'s `ops`.
pub mod role {
    /// Today's protocol (`list`, `read`, `write`, `roots`…); one process per
    /// contribution, started on first use without arguments.
    pub const FILESYSTEM: &str = "filesystem";
    /// The same requests on a mounted archive; one process per mount,
    /// started with the archive's snapshot.
    pub const CONTAINER: &str = "container";
    /// `view_open`: a file shown as text, an image or a table.
    pub const VIEWER: &str = "viewer";
    /// `run`: commands for the palette, the context menu and key bindings.
    pub const COMMAND: &str = "command";
    /// `details` for other plugins' items: extra lazy columns.
    pub const COLUMNS: &str = "columns";
}

/// A package's manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    /// The package id: lower-case letters, digits, `-` and `_`.
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub contributions: Vec<Contribution>,
    /// Contributions of types this xcmd doesn't know, by id and type: skipped,
    /// so a package can carry them before an xcmd that understands them.
    pub skipped: Vec<(String, String)>,
}

/// One contribution of a package.
#[derive(Debug, Clone, PartialEq)]
pub struct Contribution {
    /// Unique within the package; same rules as package ids.
    pub id: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Executable(Executable),
    Grammar(Grammar),
    Theme(Theme),
}

/// A program speaking the protocol.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Executable {
    /// Relative to the package folder, with `/`; without the `.exe` suffix,
    /// which is added on Windows (unless `interpreter` runs it).
    pub path: String,
    /// A program looked up on `PATH`, with arguments, that runs `path`
    /// (`["python3"]`); empty: `path` is run itself.
    pub interpreter: Vec<String>,
    /// The roles it serves (see [`role`]); never empty.
    pub roles: Vec<String>,
    /// Shown for it before it runs: drive menu, tabs, Settings.
    pub name: Option<String>,
    pub root_name: Option<String>,
    pub root_icon: Option<String>,
    /// Static actions (`root_action`), with whether the palette lists them.
    pub actions: Vec<Action>,
    /// A container's `match` and `create`, which decide what it opens and
    /// what Pack offers.
    pub container: Option<ContainerRules>,
}

/// A static action of a file system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub action: RootAction,
    /// Listed in the command palette.
    pub palette: bool,
}

/// A TextMate grammar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grammar {
    pub path: String,
    /// The language menu's name for it.
    pub name: String,
    /// Its scope (`source.ssh-config`).
    pub scope: String,
    /// File names it is for: exact names, or `*.ext` patterns.
    pub files: Vec<String>,
    /// A regular expression the first line of a file it is for matches.
    pub first_line: Option<String>,
}

/// An xcmd theme file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub path: String,
}

/// The `match` and `create` of container contribution `id` of the
/// manifest `json`: a provider answers `hello` with what its package's
/// manifest says, so the rules are written once. Panics if they aren't
/// there (the manifest is part of the provider's source).
pub fn container_rules(json: &str, id: &str) -> ContainerRules {
    let manifest = Manifest::parse(json).expect("the package's plugin.json");
    match manifest.contribution(id).map(|c| &c.kind) {
        Some(Kind::Executable(Executable { container: Some(rules), .. })) => rules.clone(),
        _ => panic!("no container rules for {id:?} in the package's plugin.json"),
    }
}

/// Can `id` be a package or contribution id?
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// The long key of contribution `contribution` of package `package`.
pub fn key(package: &str, contribution: &str) -> String {
    format!("{package}.{contribution}")
}

/// A long key's package and contribution; None for anything else (a package
/// id alone, or a malformed key).
pub fn split_key(key: &str) -> Option<(&str, &str)> {
    let (package, contribution) = key.split_once('.')?;
    (valid_id(package) && valid_id(contribution)).then_some((package, contribution))
}

/// A path inside a package: relative, with `/`, no empty, `.` or `..` parts.
fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && !path.contains(':')
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

impl Manifest {
    /// Reads and checks a manifest.
    pub fn parse(text: &str) -> Result<Manifest, String> {
        Manifest::from_json(&json::parse(text)?)
    }

    pub fn from_json(v: &Json) -> Result<Manifest, String> {
        let s = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_owned);
        match v.get("manifest").and_then(Json::as_i64) {
            Some(MANIFEST_VERSION) => {}
            Some(other) => return Err(format!("unsupported manifest version {other}")),
            None => return Err("missing \"manifest\"".into()),
        }
        let id = s("id").ok_or("missing \"id\"")?;
        if !valid_id(&id) || id == APP_PACKAGE {
            return Err(format!("invalid package id {id:?}"));
        }
        let name = s("name").filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
        let mut contributions: Vec<Contribution> = Vec::new();
        let mut skipped = Vec::new();
        for c in v.get("contributes").and_then(Json::as_array).unwrap_or_default() {
            let cid = c.get("id").and_then(Json::as_str).ok_or("contribution without \"id\"")?;
            if !valid_id(cid) {
                return Err(format!("invalid contribution id {cid:?}"));
            }
            if contributions.iter().any(|known| known.id == cid) || skipped.iter().any(|(known, _)| known == cid) {
                return Err(format!("duplicate contribution id {cid:?}"));
            }
            let ty = c.get("type").and_then(Json::as_str).ok_or_else(|| format!("contribution {cid:?} without \"type\""))?;
            let kind = match ty {
                "executable" => Kind::Executable(Executable::from_json(c).map_err(|e| format!("contribution {cid:?}: {e}"))?),
                "grammar" => Kind::Grammar(Grammar::from_json(c).map_err(|e| format!("contribution {cid:?}: {e}"))?),
                "theme" => Kind::Theme(Theme {
                    path: c.get("path").and_then(Json::as_str).filter(|p| valid_path(p))
                        .ok_or_else(|| format!("contribution {cid:?}: invalid \"path\""))?.to_owned(),
                }),
                other => {
                    skipped.push((cid.to_owned(), other.to_owned()));
                    continue;
                }
            };
            contributions.push(Contribution { id: cid.to_owned(), kind });
        }
        Ok(Manifest { id, name, version: s("version"), description: s("description"), contributions, skipped })
    }

    /// A manifest for a loose executable (one without a manifest), from its
    /// `hello`: its package id is what `hello` names, else `fallback_id`
    /// (from its file name); its one contribution is what `hello` names,
    /// else [`DEFAULT_CONTRIBUTION`].
    pub fn from_hello(info: &PluginInfo, fallback_id: &str, path: &str) -> Manifest {
        let id = info.package.clone().filter(|p| valid_id(p) && p != APP_PACKAGE).unwrap_or_else(|| fallback_id.to_owned());
        let contribution = info.contribution.clone().filter(|c| valid_id(c)).unwrap_or_else(|| DEFAULT_CONTRIBUTION.to_owned());
        let mut executable = Executable::from_hello(info);
        executable.path = path.to_owned();
        Manifest {
            id,
            name: info.name.clone(),
            version: info.version.clone(),
            description: None,
            contributions: vec![Contribution { id: contribution, kind: Kind::Executable(executable) }],
            skipped: Vec::new(),
        }
    }

    pub fn contribution(&self, id: &str) -> Option<&Contribution> {
        self.contributions.iter().find(|c| c.id == id)
    }

    /// The executables, with their contribution ids.
    pub fn executables(&self) -> impl Iterator<Item = (&str, &Executable)> {
        self.contributions.iter().filter_map(|c| match &c.kind {
            Kind::Executable(e) => Some((c.id.as_str(), e)),
            _ => None,
        })
    }

    /// The manifest as JSON (without the contributions it skipped).
    pub fn write_json(&self) -> String {
        let mut o = ObjWriter::new(String::new());
        o.int("manifest", MANIFEST_VERSION);
        o.str("id", &self.id);
        o.str("name", &self.name);
        if let Some(version) = &self.version { o.str("version", version); }
        if let Some(description) = &self.description { o.str("description", description); }
        let out = o.key("contributes");
        out.push('[');
        for (i, c) in self.contributions.iter().enumerate() {
            if i > 0 { out.push(','); }
            out.push_str(&c.write_json());
        }
        out.push(']');
        o.finish()
    }
}

impl Contribution {
    fn write_json(&self) -> String {
        let mut o = ObjWriter::new(String::new());
        match &self.kind {
            Kind::Executable(e) => {
                o.str("type", "executable");
                o.str("id", &self.id);
                o.str("path", &e.path);
                if !e.interpreter.is_empty() { o.str_array("interpreter", &e.interpreter); }
                o.str_array("roles", &e.roles);
                if let Some(name) = &e.name { o.str("name", name); }
                if let Some(name) = &e.root_name { o.str("root_name", name); }
                if let Some(icon) = &e.root_icon { o.str("root_icon", icon); }
                if !e.actions.is_empty() {
                    let out = o.key("actions");
                    out.push('[');
                    for (i, a) in e.actions.iter().enumerate() {
                        if i > 0 { out.push(','); }
                        let mut item = ObjWriter::new(String::new());
                        item.str("id", &a.action.id);
                        item.str("title", &a.action.title);
                        if a.palette { item.raw("palette", "true"); }
                        out.push_str(&item.finish());
                    }
                    out.push(']');
                }
                if let Some(rules) = &e.container {
                    o.raw("match", &rules.write_match());
                    if let Some(create) = rules.write_create() { o.raw("create", &create); }
                }
            }
            Kind::Grammar(g) => {
                o.str("type", "grammar");
                o.str("id", &self.id);
                o.str("path", &g.path);
                o.str("name", &g.name);
                o.str("scope", &g.scope);
                o.str_array("files", &g.files);
                if let Some(first) = &g.first_line { o.str("first_line", first); }
            }
            Kind::Theme(t) => {
                o.str("type", "theme");
                o.str("id", &self.id);
                o.str("path", &t.path);
            }
        }
        o.finish()
    }
}

impl Executable {
    fn from_json(c: &Json) -> Result<Executable, String> {
        let s = |k: &str| c.get(k).and_then(Json::as_str).map(str::to_owned);
        let path = s("path").filter(|p| valid_path(p)).ok_or("invalid \"path\"")?;
        let roles = str_array(c.get("roles"));
        if roles.is_empty() {
            return Err("no \"roles\"".into());
        }
        let container = match c.get("match") {
            Some(matching) => {
                let rules = ContainerRules::from_json(matching, c.get("create"))?;
                if !rules.is_valid() {
                    return Err("invalid \"match\"".into());
                }
                Some(rules)
            }
            None => None,
        };
        if roles.iter().any(|r| r == role::CONTAINER) && container.is_none() {
            return Err("a container needs \"match\"".into());
        }
        let actions = c.get("actions").and_then(Json::as_array).unwrap_or_default().iter()
            .filter_map(|a| Some(Action {
                action: RootAction::from_json(a)?,
                palette: a.get("palette").and_then(Json::as_bool).unwrap_or(false),
            }))
            .collect();
        Ok(Executable {
            path,
            interpreter: str_array(c.get("interpreter")),
            roles,
            name: s("name"),
            root_name: s("root_name"),
            root_icon: s("root_icon"),
            actions,
            container,
        })
    }

    /// The manifest members of an executable that has no manifest, from its
    /// `hello` (`path` is left empty).
    pub fn from_hello(info: &PluginInfo) -> Executable {
        Executable {
            path: String::new(),
            interpreter: Vec::new(),
            roles: info.roles_or_default(),
            name: Some(info.name.clone()),
            root_name: info.root_name.clone(),
            root_icon: info.root_icon.clone(),
            actions: info.actions.iter().map(|a| Action { action: a.clone(), palette: false }).collect(),
            container: info.container.clone(),
        }
    }

    pub fn serves(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }

    /// Where `hello` disagrees with this manifest entry of contribution
    /// `key` (`package.contribution`): one line per difference, for the
    /// packaging tool and the log. Members `hello` doesn't send aren't
    /// compared.
    pub fn differences(&self, key: &str, info: &PluginInfo) -> Vec<String> {
        let mut out = Vec::new();
        if let Some((package, contribution)) = split_key(key) {
            if info.package.as_deref().is_some_and(|p| p != package) {
                out.push(format!("hello names package {:?}, the manifest {package:?}", info.package.as_deref().unwrap_or("")));
            }
            if info.contribution.as_deref().is_some_and(|c| c != contribution) {
                out.push(format!("hello names contribution {:?}, the manifest {contribution:?}", info.contribution.as_deref().unwrap_or("")));
            }
        }
        if !info.roles.is_empty() && info.roles != self.roles {
            out.push(format!("hello serves {:?}, the manifest {:?}", info.roles, self.roles));
        }
        if info.container.is_some() && info.container != self.container {
            out.push("hello's container rules differ from the manifest's match and create".into());
        }
        out
    }
}

impl Grammar {
    fn from_json(c: &Json) -> Result<Grammar, String> {
        let s = |k: &str| c.get(k).and_then(Json::as_str).map(str::to_owned);
        let path = s("path").filter(|p| valid_path(p)).ok_or("invalid \"path\"")?;
        let scope = s("scope").filter(|s| !s.is_empty()).ok_or("missing \"scope\"")?;
        Ok(Grammar {
            path,
            name: s("name").filter(|n| !n.is_empty()).unwrap_or_else(|| scope.clone()),
            scope,
            files: str_array(c.get("files")),
            first_line: s("first_line"),
        })
    }

    /// Is the grammar for a file named `name`?
    pub fn matches_name(&self, name: &str) -> bool {
        self.files.iter().any(|pattern| match pattern.strip_prefix("*.") {
            Some(ext) => name.rsplit_once('.').is_some_and(|(stem, e)| !stem.is_empty() && e.eq_ignore_ascii_case(ext)),
            None => pattern == name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Response;

    const ARCHIVES: &str = r#"{"manifest":1,"id":"archives","name":"Archives","version":"1.4.0",
      "description":"Browse, edit and create archives",
      "contributes":[
        {"type":"executable","id":"zip","path":"bin/xcmd-plugin-zip","roles":["container"],
         "match":{"extensions":["zip","jar"],"signatures":[{"bytes":"504b0304"},{"bytes":"504b0506"}]},
         "create":{"extensions":["zip"],"levels":["store","fast","normal","best"]}},
        {"type":"executable","id":"tar","path":"bin/xcmd-plugin-tar","roles":["container"],
         "match":{"extensions":["tar"],"signatures":[{"offset":257,"bytes":"757374617200"}]}},
        {"type":"grammar","id":"ini","path":"grammars/ini.json","scope":"source.ini","files":["*.ini"]},
        {"type":"icons","id":"later","path":"icons"}]}"#;

    #[test]
    fn reads_contributions_and_skips_unknown_types() {
        let m = Manifest::parse(ARCHIVES).unwrap();
        assert_eq!((m.id.as_str(), m.name.as_str(), m.version.as_deref()), ("archives", "Archives", Some("1.4.0")));
        assert_eq!(m.contributions.len(), 3);
        assert_eq!(m.skipped, vec![("later".to_owned(), "icons".to_owned())]);
        let (id, zip) = m.executables().next().unwrap();
        assert_eq!(id, "zip");
        let rules = zip.container.as_ref().unwrap();
        assert!(rules.matches_name("a.JAR") && rules.matches_content(b"PK\x03\x04"));
        assert_eq!(rules.create.as_ref().unwrap().levels.len(), 4);
        let Kind::Grammar(ini) = &m.contribution("ini").unwrap().kind else { panic!() };
        assert!(ini.matches_name("setup.INI") && !ini.matches_name(".ini"));
    }

    #[test]
    fn written_manifest_reads_back_the_same() {
        let m = Manifest::parse(ARCHIVES).unwrap();
        let again = Manifest::parse(&m.write_json()).unwrap();
        assert_eq!(again.contributions, m.contributions);
        assert_eq!((again.id, again.description), (m.id, m.description));
    }

    #[test]
    fn refuses_what_it_cannot_trust() {
        for bad in [
            r#"{"id":"x"}"#,
            r#"{"manifest":2,"id":"x"}"#,
            r#"{"manifest":1,"id":"X.y"}"#,
            r#"{"manifest":1,"id":"xcmd"}"#,
            r#"{"manifest":1,"id":"x","contributes":[{"type":"theme","id":"t","path":"../t.toml"}]}"#,
            r#"{"manifest":1,"id":"x","contributes":[{"type":"theme","id":"t","path":"C:/t.toml"}]}"#,
            r#"{"manifest":1,"id":"x","contributes":[{"type":"executable","id":"e","path":"e"}]}"#,
            r#"{"manifest":1,"id":"x","contributes":[{"type":"executable","id":"e","path":"e","roles":["container"]}]}"#,
            r#"{"manifest":1,"id":"x","contributes":[{"type":"theme","id":"t","path":"a"},{"type":"theme","id":"t","path":"b"}]}"#,
        ] {
            assert!(Manifest::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keys_tell_packages_from_contributions() {
        assert_eq!(key("sftp", "files"), "sftp.files");
        assert_eq!(split_key("archives.zip"), Some(("archives", "zip")));
        assert_eq!(split_key("sftp"), None);
        assert_eq!(split_key("a.b.c"), None);
    }

    fn hello(line: &str) -> PluginInfo {
        match Response::from_line(line).unwrap() {
            Response::Hello { info, .. } => *info,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn loose_executables_say_what_they_are_or_get_defaults() {
        let named = hello(r#"{"id":0,"type":"hello","name":"ZIP","package":"archives","contribution":"zip","container":{"extensions":["zip"]}}"#);
        let m = Manifest::from_hello(&named, "zip", "xcmd-plugin-zip");
        assert_eq!((m.id.as_str(), m.contributions[0].id.as_str()), ("archives", "zip"));
        let Kind::Executable(e) = &m.contributions[0].kind else { panic!() };
        assert_eq!(e.roles, vec!["container"]);
        assert!(e.differences("archives.zip", &named).is_empty());
        assert_eq!(e.differences("archives.tar", &named).len(), 1);

        let plain = hello(r#"{"id":0,"type":"hello","name":"FTP","root_icon":"drive","actions":[{"id":"new","title":"New…"}]}"#);
        let m = Manifest::from_hello(&plain, "ftp", "xcmd-plugin-ftp");
        assert_eq!((m.id.as_str(), m.contributions[0].id.as_str()), ("ftp", "files"));
        let Kind::Executable(e) = &m.contributions[0].kind else { panic!() };
        assert_eq!((e.roles.clone(), e.actions.len()), (vec!["filesystem".to_owned()], 1));
    }

    #[test]
    fn hello_round_trips_identity_roles_and_actions() {
        let line = r#"{"id":0,"type":"hello","name":"SFTP","package":"sftp","contribution":"files","roles":["filesystem"],"actions":[{"id":"new-connection","title":"New SFTP connection…"}],"container":{"extensions":["x"],"create":{"extensions":["x"],"levels":[]}}}"#;
        let info = hello(line);
        let again = hello(&Response::Hello { id: 0, info: Box::new(info.clone()) }.to_line());
        assert_eq!(again, info);
        assert_eq!(info.actions[0].title, "New SFTP connection…");
    }
}
