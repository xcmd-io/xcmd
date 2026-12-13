//! The user's column settings for one plugin: which of its columns are
//! shown, in what order, and how wide.
//!
//! Plugins declare their columns (`hello`); these settings are applied on
//! top, by column key, and saved as one line per plugin:
//!
//! ```text
//! name ext size:84 modified:140 -version
//! ```
//!
//! Keys in display order, `-key` for a hidden column and `key:width` for a
//! width the user set (in points). A column the line doesn't mention is one
//! the plugin added since: it keeps its declared default and goes right after
//! the column it follows in the plugin's own order. A key the plugin no
//! longer declares is kept, in its place, so a plugin that is missing for a
//! while (or an older version of it) doesn't wipe the settings.
//!
//! A plugin can have several such setups, [`ColumnSets`]: its default one,
//! which tabs show unless they pick another, and named ones (as Total
//! Commander's custom column views). Widths belong to the set: every tab
//! showing a set shows it the same.

use std::collections::BTreeMap;

use xcmd_protocol::{ColumnDef, ColumnType};

/// Narrowest a column can be made (points).
pub const MIN_WIDTH: f32 = 32.0;
/// Widest a column can be saved as (points).
pub const MAX_WIDTH: f32 = 2000.0;

/// One column, as the user set it up.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnPref {
    pub key: String,
    pub visible: bool,
    /// Width the user set; `None` = the plugin's.
    pub width: Option<f32>,
}

/// The settings of one plugin's columns. Empty = the plugin's defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnPrefs {
    entries: Vec<ColumnPref>,
}

/// A column can be hidden unless it is the name column (it holds the cursor,
/// the icons and the names).
pub fn can_hide(def: &ColumnDef) -> bool {
    def.kind != ColumnType::Name
}

/// A column can be resized unless it is the name column (it takes the room
/// the others leave).
pub fn can_resize(def: &ColumnDef) -> bool {
    def.kind != ColumnType::Name
}

/// A key can be saved: not empty, and none of the characters the line uses.
fn savable(key: &str) -> bool {
    !key.is_empty() && !key.starts_with('-') && !key.contains(|c: char| c.is_whitespace() || c == ':' || c == '#' || c == ';')
}

fn clamp_width(w: f32) -> Option<f32> {
    w.is_finite().then(|| w.clamp(MIN_WIDTH, MAX_WIDTH))
}

impl ColumnPrefs {
    /// No settings: the plugin's own columns.
    pub const EMPTY: ColumnPrefs = ColumnPrefs { entries: Vec::new() };

    /// Reads a saved line. Malformed parts are skipped; a key given twice
    /// counts once (the first time).
    pub fn parse(text: &str) -> ColumnPrefs {
        let mut entries: Vec<ColumnPref> = Vec::new();
        for token in text.split_whitespace() {
            let (visible, rest) = match token.strip_prefix('-') {
                Some(rest) => (false, rest),
                None => (true, token),
            };
            let (key, width) = match rest.split_once(':') {
                Some((key, w)) => match w.parse::<f32>().ok().and_then(clamp_width) {
                    Some(w) => (key, Some(w)),
                    None => continue,
                },
                None => (rest, None),
            };
            if !savable(key) || entries.iter().any(|e| e.key == key) {
                continue;
            }
            entries.push(ColumnPref { key: key.to_owned(), visible, width });
        }
        ColumnPrefs { entries }
    }

    /// The line to save.
    pub fn to_setting(&self) -> String {
        let mut out = String::new();
        for e in &self.entries {
            if !out.is_empty() {
                out.push(' ');
            }
            if !e.visible {
                out.push('-');
            }
            out.push_str(&e.key);
            if let Some(w) = e.width {
                out.push_str(&format!(":{}", w.round() as i64));
            }
        }
        out
    }

    /// Nothing set: the plugin's defaults apply.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The plugin's columns as the user set them up, in display order: every
    /// declared column once. The name column is always shown.
    pub fn resolve(&self, declared: &[ColumnDef]) -> Vec<ColumnPref> {
        let mut out: Vec<ColumnPref> =
            self.entries.iter().filter(|e| declared.iter().any(|d| d.key == e.key)).cloned().collect();
        // Columns not mentioned (new in the plugin): after the column they
        // follow in the plugin's order, which is placed by then.
        for (j, d) in declared.iter().enumerate() {
            if out.iter().any(|e| e.key == d.key) {
                continue;
            }
            let at = match j.checked_sub(1) {
                Some(prev) => out.iter().position(|e| e.key == declared[prev].key).map_or(0, |i| i + 1),
                None => 0,
            };
            out.insert(at, ColumnPref { key: d.key.clone(), visible: d.visible, width: None });
        }
        for e in &mut out {
            if let Some(d) = declared.iter().find(|d| d.key == e.key) {
                if !can_hide(d) {
                    e.visible = true;
                }
                if !can_resize(d) {
                    e.width = None;
                }
            }
        }
        out
    }

    /// The declared columns with these settings applied, in display order:
    /// for each, its index in `declared`, and the column with the user's
    /// visibility and width.
    pub fn apply(&self, declared: &[ColumnDef]) -> Vec<(usize, ColumnDef)> {
        self.resolve(declared)
            .into_iter()
            .filter_map(|p| {
                let i = declared.iter().position(|d| d.key == p.key)?;
                let mut def = declared[i].clone();
                def.visible = p.visible;
                if p.width.is_some() {
                    def.width = p.width;
                }
                Some((i, def))
            })
            .collect()
    }

    /// Saves `resolved` (every declared column, in display order) as the new
    /// settings, keeping keys the plugin doesn't declare where they were.
    /// The plugin's defaults are saved as nothing at all.
    fn store(&mut self, declared: &[ColumnDef], mut resolved: Vec<ColumnPref>) -> bool {
        let before = self.clone();
        let mut defaults = ColumnPrefs::default().resolve(declared);
        defaults.retain(|e| savable(&e.key));
        resolved.retain(|e| savable(&e.key));
        let unknown: Vec<(Option<String>, ColumnPref)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !declared.iter().any(|d| d.key == e.key))
            .map(|(i, e)| (i.checked_sub(1).map(|p| self.entries[p].key.clone()), e.clone()))
            .collect();
        let mut entries = if resolved == defaults && unknown.is_empty() { Vec::new() } else { resolved };
        for (prev, e) in unknown {
            let at = match prev {
                None => 0,
                Some(k) => entries.iter().position(|x| x.key == k).map_or(entries.len(), |i| i + 1),
            };
            entries.insert(at, e);
        }
        *self = ColumnPrefs { entries };
        *self != before
    }

    /// Shows or hides column `key`. False if nothing changed (also for the
    /// name column, which can't be hidden).
    pub fn set_visible(&mut self, declared: &[ColumnDef], key: &str, visible: bool) -> bool {
        if !savable(key) || !declared.iter().any(|d| d.key == key && can_hide(d)) {
            return false;
        }
        let mut r = self.resolve(declared);
        let Some(e) = r.iter_mut().find(|e| e.key == key) else { return false };
        if e.visible == visible {
            return false;
        }
        e.visible = visible;
        self.store(declared, r)
    }

    /// Sets the width of column `key` (`None`: back to the plugin's).
    pub fn set_width(&mut self, declared: &[ColumnDef], key: &str, width: Option<f32>) -> bool {
        if !savable(key) || !declared.iter().any(|d| d.key == key && can_resize(d)) {
            return false;
        }
        let width = match width {
            Some(w) => match clamp_width(w) {
                Some(w) => Some(w),
                None => return false,
            },
            None => None,
        };
        let mut r = self.resolve(declared);
        let Some(e) = r.iter_mut().find(|e| e.key == key) else { return false };
        e.width = width;
        self.store(declared, r)
    }

    /// Moves column `key` to just before column `before` (`None`: to the end).
    pub fn move_before(&mut self, declared: &[ColumnDef], key: &str, before: Option<&str>) -> bool {
        if before == Some(key) || !savable(key) {
            return false;
        }
        let mut r = self.resolve(declared);
        let Some(from) = r.iter().position(|e| e.key == key) else { return false };
        let e = r.remove(from);
        let to = match before {
            Some(b) => match r.iter().position(|x| x.key == b) {
                Some(i) => i,
                None => return false,
            },
            None => r.len(),
        };
        r.insert(to, e);
        self.store(declared, r)
    }

    /// Moves column `key` by `delta` places in the display order (negative:
    /// towards the start), as far as it can go.
    pub fn move_by(&mut self, declared: &[ColumnDef], key: &str, delta: isize) -> bool {
        if !savable(key) {
            return false;
        }
        let mut r = self.resolve(declared);
        let Some(from) = r.iter().position(|e| e.key == key) else { return false };
        let to = (from as isize + delta).clamp(0, r.len() as isize - 1) as usize;
        if to == from {
            return false;
        }
        let e = r.remove(from);
        r.insert(to, e);
        self.store(declared, r)
    }
}

/// Longest name of a column set, in characters.
pub const MAX_SET_NAME: usize = 40;

/// A plugin's column sets: the default one, which a tab shows unless it
/// picks another, and named ones. A name is never empty or "Default" (in
/// any letter case), nor "Top level", and no two differ only in letter case.
///
/// Besides them, `layouts`: the settings of the other sets of columns the
/// plugin declares, by layout key: its top level's (`""`, drives,
/// connections) and those its `location` names for some folders (a
/// database's tables). Every tab in such a folder shows them, whatever set
/// it picked; they have no sets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnSets {
    pub default: ColumnPrefs,
    named: BTreeMap<String, ColumnPrefs>,
    pub layouts: BTreeMap<String, ColumnPrefs>,
}

impl ColumnSets {
    pub fn with_default(default: ColumnPrefs) -> Self {
        ColumnSets { default, ..ColumnSets::default() }
    }

    /// Nothing set: the plugin's own columns, and no named sets.
    pub fn is_empty(&self) -> bool {
        self.default.is_empty() && self.named.is_empty() && self.layouts.values().all(ColumnPrefs::is_empty)
    }

    /// The columns a tab asking for set `name` shows: in a folder of layout
    /// `layout` (see `PluginInfo::layout_at`), the layout's, whatever the
    /// set.
    pub fn prefs_at(&self, name: Option<&str>, layout: Option<&str>) -> &ColumnPrefs {
        static NONE: ColumnPrefs = ColumnPrefs::EMPTY;
        match layout {
            Some(key) => self.layouts.get(key).unwrap_or(&NONE),
            None => self.prefs(name),
        }
    }

    /// The same, to change it.
    pub fn prefs_at_mut(&mut self, name: Option<&str>, layout: Option<&str>) -> &mut ColumnPrefs {
        match layout {
            Some(key) => self.layouts.entry(key.to_owned()).or_default(),
            None => self.prefs_mut(name),
        }
    }

    /// The named sets, by name (in no particular order).
    pub fn named(&self) -> impl Iterator<Item = (&str, &ColumnPrefs)> {
        self.named.iter().map(|(n, p)| (n.as_str(), p))
    }

    /// The names of the named sets, as menus list them (ignoring case).
    pub fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.named.keys().map(String::as_str).collect();
        names.sort_by_key(|n| (n.to_lowercase(), n.to_string()));
        names
    }

    /// The set a tab asking for `name` shows: that set if there is one by
    /// that name, else the default (`None`).
    pub fn resolve(&self, name: Option<&str>) -> Option<&str> {
        let name = name?;
        self.named.get_key_value(name).map(|(n, _)| n.as_str())
    }

    /// The columns of the set a tab asking for `name` shows.
    pub fn prefs(&self, name: Option<&str>) -> &ColumnPrefs {
        self.resolve(name).and_then(|n| self.named.get(n)).unwrap_or(&self.default)
    }

    /// The same, to change it.
    pub fn prefs_mut(&mut self, name: Option<&str>) -> &mut ColumnPrefs {
        match name.filter(|n| self.named.contains_key(*n)) {
            Some(n) => self.named.get_mut(n).expect("checked"),
            None => &mut self.default,
        }
    }

    /// Whether `name` (trimmed) can be the name of a set: renaming set
    /// `except`, its own name may stay (in another letter case too). Gives
    /// the trimmed name, or what is wrong with it.
    pub fn check_name(&self, name: &str, except: Option<&str>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Type a name for the column set".into());
        }
        if name.eq_ignore_ascii_case("default") {
            return Err("“Default” is the plugin's own set".into());
        }
        if name.eq_ignore_ascii_case("top level") {
            return Err("“Top level” is the columns of the plugin's top level".into());
        }
        if name.chars().any(char::is_control) {
            return Err("A name can't contain control characters".into());
        }
        if name.chars().count() > MAX_SET_NAME {
            return Err(format!("At most {MAX_SET_NAME} characters"));
        }
        let lower = name.to_lowercase();
        if let Some(taken) = self.named.keys().find(|n| n.to_lowercase() == lower && Some(n.as_str()) != except) {
            return Err(format!("There is a set “{taken}” already"));
        }
        Ok(name.to_owned())
    }

    /// Makes a set called `name`, a copy of the set a tab asking for `from`
    /// shows. Gives its name as saved.
    pub fn create(&mut self, name: &str, from: Option<&str>) -> Result<String, String> {
        let name = self.check_name(name, None)?;
        let prefs = self.prefs(from).clone();
        self.named.insert(name.clone(), prefs);
        Ok(name)
    }

    /// Renames set `old` to `new`. Gives the new name as saved.
    pub fn rename(&mut self, old: &str, new: &str) -> Result<String, String> {
        if !self.named.contains_key(old) {
            return Err(format!("There is no set “{old}”"));
        }
        let new = self.check_name(new, Some(old))?;
        let prefs = self.named.remove(old).expect("checked");
        self.named.insert(new.clone(), prefs);
        Ok(new)
    }

    /// Removes set `name`; false if there is none.
    pub fn delete(&mut self, name: &str) -> bool {
        self.named.remove(name).is_some()
    }

    /// Adds a saved set (when loading); false if its name can't be one.
    pub fn insert_named(&mut self, name: &str, prefs: ColumnPrefs) -> bool {
        match self.check_name(name, None) {
            Ok(n) if n == name => {
                self.named.insert(n, prefs);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> Vec<ColumnDef> {
        vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef { width: Some(56.0), ..ColumnDef::new("ext", "Ext", ColumnType::Ext) },
            ColumnDef { lazy: true, ..ColumnDef::new("version", "Version", ColumnType::Version) },
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
        ]
    }

    fn order(p: &ColumnPrefs, declared: &[ColumnDef]) -> String {
        p.resolve(declared)
            .iter()
            .map(|e| format!("{}{}", if e.visible { "" } else { "-" }, e.key))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn empty_means_the_plugins_columns() {
        let d = local();
        let p = ColumnPrefs::default();
        assert_eq!(order(&p, &d), "name ext version size modified");
        let applied = p.apply(&d);
        assert_eq!(applied.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
        assert_eq!(applied[1].1.width, Some(56.0));
        assert_eq!(p.to_setting(), "");
    }

    #[test]
    fn parse_and_save() {
        let p = ColumnPrefs::parse("  name ext size:84.4 modified:140 -version ");
        assert_eq!(p.to_setting(), "name ext size:84 modified:140 -version");
        assert_eq!(ColumnPrefs::parse(&p.to_setting()), ColumnPrefs::parse("name ext size:84 modified:140 -version"));
        // Malformed parts are skipped, duplicates count once, widths are clamped.
        let messy = ColumnPrefs::parse("size:wide - -: :5 name name:90 ext:1 modified:NaN version:99999");
        assert_eq!(messy.to_setting(), "name ext:32 version:2000");
    }

    #[test]
    fn applies_order_visibility_and_width() {
        let d = local();
        let p = ColumnPrefs::parse("size:84 name -ext modified version");
        let applied = p.apply(&d);
        let keys: Vec<&str> = applied.iter().map(|(_, c)| c.key.as_str()).collect();
        assert_eq!(keys, ["size", "name", "ext", "modified", "version"]);
        assert_eq!(applied.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [3, 0, 1, 4, 2]);
        assert_eq!(applied[0].1.width, Some(84.0));
        assert!(!applied[2].1.visible);
        assert_eq!(applied[2].1.width, Some(56.0), "the plugin's width when the user set none");
        // The original column is otherwise kept (lazy stays lazy).
        assert!(applied[4].1.lazy);
    }

    #[test]
    fn name_is_always_shown_and_never_resized() {
        let d = local();
        let p = ColumnPrefs::parse("-name:300 ext");
        let r = p.resolve(&d);
        assert_eq!((r[0].key.as_str(), r[0].visible, r[0].width), ("name", true, None));
        let mut p = ColumnPrefs::default();
        assert!(!p.set_visible(&d, "name", false));
        assert!(!p.set_width(&d, "name", Some(200.0)));
        assert!(p.is_empty());
    }

    #[test]
    fn new_plugin_columns_go_after_the_one_they_follow() {
        // Saved before the plugin had Version and Owner.
        let saved = ColumnPrefs::parse("size name -ext modified");
        let mut d = local();
        d.push(ColumnDef { visible: false, ..ColumnDef::new("owner", "Owner", ColumnType::Text) });
        assert_eq!(order(&saved, &d), "size name -ext version modified -owner");
        // A new first column goes first.
        let mut d2 = vec![ColumnDef::new("flag", "Flag", ColumnType::Text)];
        d2.extend(local());
        assert_eq!(order(&ColumnPrefs::parse("ext name"), &d2), "flag ext version size modified name");
    }

    #[test]
    fn unknown_keys_are_kept_in_place() {
        let d = local();
        let mut p = ColumnPrefs::parse("gone name ext lost size version modified");
        assert_eq!(order(&p, &d), "name ext size version modified");
        assert!(p.set_visible(&d, "size", false));
        assert_eq!(p.to_setting(), "gone name ext lost -size version modified");
        // A plugin that isn't there declares nothing: the line is kept whole.
        assert_eq!(ColumnPrefs::parse("name -ext").resolve(&[]), []);
    }

    #[test]
    fn edits() {
        let d = local();
        let mut p = ColumnPrefs::default();
        assert!(p.set_visible(&d, "version", false));
        assert_eq!(p.to_setting(), "name ext -version size modified");
        assert!(!p.set_visible(&d, "version", false), "no change");
        assert!(!p.set_visible(&d, "nope", false));

        assert!(p.set_width(&d, "size", Some(90.6)));
        assert_eq!(p.to_setting(), "name ext -version size:91 modified");
        assert!(p.set_width(&d, "size", Some(1.0)));
        assert_eq!(p.to_setting(), "name ext -version size:32 modified");
        assert!(!p.set_width(&d, "size", Some(f32::NAN)));

        assert!(p.move_before(&d, "modified", Some("ext")));
        assert_eq!(order(&p, &d), "name modified ext -version size");
        assert!(!p.move_before(&d, "modified", Some("ext")), "already there");
        assert!(!p.move_before(&d, "modified", Some("modified")));
        assert!(!p.move_before(&d, "modified", Some("nope")));
        assert!(p.move_before(&d, "name", None));
        assert_eq!(order(&p, &d), "modified ext -version size name");

        assert!(p.move_by(&d, "name", -1));
        assert_eq!(order(&p, &d), "modified ext -version name size");
        assert!(!p.move_by(&d, "modified", -1), "already first");
        assert!(p.move_by(&d, "ext", 10));
        assert_eq!(order(&p, &d), "modified -version name size ext");
    }

    #[test]
    fn back_to_defaults_saves_nothing() {
        let d = local();
        let mut p = ColumnPrefs::default();
        assert!(p.set_visible(&d, "ext", false));
        assert!(p.set_width(&d, "size", Some(100.0)));
        assert!(p.set_visible(&d, "ext", true));
        assert!(p.set_width(&d, "size", None));
        assert!(p.is_empty());
        assert!(p.move_by(&d, "size", -1));
        assert!(p.move_by(&d, "size", 1));
        assert!(p.is_empty());
    }

    #[test]
    fn keys_that_cant_be_saved_keep_their_defaults() {
        let d = vec![ColumnDef::new("name", "Name", ColumnType::Name), ColumnDef::new("odd key", "Odd", ColumnType::Text)];
        let d2 = || {
            let mut d = d.clone();
            d.push(ColumnDef::new("size", "Size", ColumnType::Size));
            d
        };
        let mut p = ColumnPrefs::default();
        assert!(!p.set_visible(&d, "odd key", false));
        assert!(!p.move_by(&d, "odd key", -1));
        assert!(p.is_empty());
        // It stays where the plugin put it, whatever else is changed.
        assert!(p.set_visible(&d2(), "size", false));
        assert_eq!(p.to_setting(), "name -size");
        assert_eq!(order(&p, &d2()), "name odd key -size");
    }

    #[test]
    fn column_sets() {
        let d = local();
        let mut sets = ColumnSets::with_default(ColumnPrefs::parse("name -ext size modified version"));
        assert!(!sets.is_empty());
        assert_eq!(sets.resolve(Some("compact")), None, "no such set: the default");
        assert_eq!(sets.prefs(Some("compact")), &sets.default);

        // A new set starts as a copy of the one shown, then goes its own way.
        assert_eq!(sets.create(" compact ", None).unwrap(), "compact");
        assert_eq!(sets.prefs(Some("compact")), &ColumnPrefs::parse("name -ext size modified version"));
        assert!(sets.prefs_mut(Some("compact")).set_visible(&d, "modified", false));
        assert_eq!(order(sets.prefs(Some("compact")), &d), "name -ext size -modified version");
        assert_eq!(order(sets.prefs(None), &d), "name -ext size modified version", "the default is unchanged");
        assert!(sets.create("Wide", Some("compact")).is_ok());
        assert_eq!(sets.prefs(Some("Wide")), sets.prefs(Some("compact")));
        assert_eq!(sets.names(), ["compact", "Wide"]);

        // Names: not empty, not Default, not twice (in any case), not too long.
        assert!(sets.check_name("  ", None).is_err());
        assert!(sets.check_name("DEFAULT", None).is_err());
        assert!(sets.check_name("Top Level", None).is_err());
        assert!(sets.check_name("COMPACT", None).unwrap_err().contains("compact"));
        assert!(sets.check_name("a\tb", None).is_err());
        assert!(sets.check_name(&"x".repeat(MAX_SET_NAME + 1), None).is_err());
        assert_eq!(sets.check_name(&"ž".repeat(MAX_SET_NAME), None).unwrap().chars().count(), MAX_SET_NAME);
        // Renaming: the same name in another case is fine.
        assert_eq!(sets.rename("compact", "Compact").unwrap(), "Compact");
        assert!(sets.rename("Compact", "wide").is_err());
        assert!(sets.rename("gone", "x").is_err());
        assert_eq!(sets.resolve(Some("Compact")), Some("Compact"));
        assert_eq!(sets.resolve(Some("compact")), None, "names are exact");

        assert!(sets.delete("Wide"));
        assert!(!sets.delete("Wide"));
        assert_eq!(sets.names(), ["Compact"]);
        // A set with the plugin's own columns is still a set.
        *sets.prefs_mut(Some("Compact")) = ColumnPrefs::default();
        sets.default = ColumnPrefs::default();
        assert!(!sets.is_empty());
        assert!(sets.delete("Compact"));
        assert!(sets.is_empty());

        // Loading: names that couldn't be made aren't taken.
        assert!(sets.insert_named("dlls", ColumnPrefs::parse("name version")));
        assert!(!sets.insert_named("DLLS", ColumnPrefs::default()));
        assert!(!sets.insert_named(" spaced ", ColumnPrefs::default()));
        assert!(!sets.insert_named("default", ColumnPrefs::default()));
        assert_eq!(sets.names(), ["dlls"]);
    }

    #[test]
    fn top_level_columns_have_no_sets() {
        let mut sets = ColumnSets::with_default(ColumnPrefs::parse("name -ext"));
        sets.create("Compact", None).unwrap();
        *sets.prefs_at_mut(None, Some("")) = ColumnPrefs::parse("name -free");
        *sets.prefs_at_mut(Some("Compact"), Some("tables")) = ColumnPrefs::parse("rows name");
        // Whatever set a tab picked, the top level and layouts show their own.
        assert_eq!(sets.prefs_at(Some("Compact"), Some("")).to_setting(), "name -free");
        assert_eq!(sets.prefs_at(None, Some("tables")).to_setting(), "rows name");
        assert_eq!(sets.prefs_at(Some("Compact"), None).to_setting(), "name -ext");
        assert!(sets.prefs_at(None, Some("columns")).is_empty());
        // Only they set: not nothing.
        let only = ColumnSets { layouts: [("".to_owned(), ColumnPrefs::parse("free name"))].into(), ..ColumnSets::default() };
        assert!(!only.is_empty());
        // A layout set back to the plugin's own: nothing.
        let reset = ColumnSets { layouts: [("tables".to_owned(), ColumnPrefs::default())].into(), ..ColumnSets::default() };
        assert!(reset.is_empty());
    }
}
