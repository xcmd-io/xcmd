//! The key map: what each key does in the file panels, and which keys run
//! a command. Built from [`defaults`] and the user's keys in settings
//! (`[app.keys]`, see the custom key bindings proposal).

use std::collections::{BTreeMap, HashMap};

use eframe::egui::{Key, Modifiers};

use crate::palette::CommandId;
use crate::panel::Move;

/// What a key does in a file panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeyAction {
    Move(Move),
    /// ← / →: the columns scrolled sideways (-1 / 1), if wider than the panel.
    ScrollColumns(f32),
    /// Shift+movement: move and select the range.
    Extend(Move),
    /// Insert (true: also move down) / Space.
    Toggle(bool),
    /// Deselects all, or with nothing selected clears the filter.
    Escape,
    Run(CommandId),
}

const MAC: bool = cfg!(target_os = "macos");

/// One key press: a key and the modifiers held with it. `command` is Ctrl
/// on Windows and Linux and Cmd on macOS (egui's command key); `mac_ctrl`
/// is macOS's Control key, apart from Cmd (always false elsewhere).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    pub key: Key,
    pub command: bool,
    pub alt: bool,
    pub shift: bool,
    pub mac_ctrl: bool,
}

/// Keys named otherwise than egui names them.
const KEY_LABELS: &[(Key, &str)] = &[
    (Key::ArrowLeft, "←"),
    (Key::ArrowRight, "→"),
    (Key::ArrowUp, "↑"),
    (Key::ArrowDown, "↓"),
    (Key::PageUp, "PgUp"),
    (Key::PageDown, "PgDn"),
    (Key::Delete, "Del"),
    (Key::Escape, "Esc"),
    (Key::Insert, "Ins"),
    (Key::Backtick, "`"),
    (Key::Period, "."),
    (Key::Comma, ","),
    (Key::Plus, "+"),
    (Key::Minus, "-"),
    (Key::Slash, "/"),
    (Key::Num0, "0"),
    (Key::Num1, "1"),
    (Key::Num2, "2"),
    (Key::Num3, "3"),
    (Key::Num4, "4"),
    (Key::Num5, "5"),
    (Key::Num6, "6"),
    (Key::Num7, "7"),
    (Key::Num8, "8"),
    (Key::Num9, "9"),
];

fn key_label(key: Key) -> &'static str {
    KEY_LABELS.iter().find(|(k, _)| *k == key).map_or_else(|| key.name(), |(_, l)| l)
}

fn key_from_label(s: &str) -> Option<Key> {
    KEY_LABELS
        .iter()
        .find(|(_, l)| l.eq_ignore_ascii_case(s))
        .map(|(k, _)| *k)
        .or_else(|| Key::from_name(s))
        .or_else(|| Key::from_name(&s.to_ascii_uppercase()))
}

impl Chord {
    /// The chord of a key event. Outside macOS, Ctrl is the command key
    /// whether egui says `ctrl` or `command` (it sets both). On macOS,
    /// Control held with Cmd counts as Cmd alone.
    pub fn from_event(key: Key, m: Modifiers) -> Chord {
        let command = m.command || (!MAC && m.ctrl);
        Chord { key, command, alt: m.alt, shift: m.shift, mac_ctrl: MAC && m.ctrl && !m.command }
    }

    /// A chord as written: `Ctrl+Shift+F5`, `Alt+←`, `F3`, `Ctrl++`, in any
    /// case. Ctrl (or Cmd) is the command key, Cmd on macOS; Control is
    /// macOS's Control key, and Ctrl elsewhere.
    pub fn parse(s: &str) -> Option<Chord> {
        let s = s.trim();
        let (mods, key) = match s.strip_suffix("++") {
            Some(mods) => (mods, "+"),
            None => match s.rsplit_once('+') {
                Some((mods, key)) if !key.is_empty() => (mods, key),
                _ => ("", s),
            },
        };
        let mut c = Chord { key: key_from_label(key.trim())?, command: false, alt: false, shift: false, mac_ctrl: false };
        for m in mods.split('+').filter(|_| !mods.is_empty()) {
            let held = match m.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "cmd" => &mut c.command,
                "control" if MAC => &mut c.mac_ctrl,
                "control" => &mut c.command,
                "alt" | "option" => &mut c.alt,
                "shift" => &mut c.shift,
                _ => return None,
            };
            if *held {
                return None;
            }
            *held = true;
        }
        Some(c)
    }

    /// As the keyboard settings show it on this system: `Cmd` for the
    /// command key on macOS, `Ctrl` for Control there and everywhere else.
    pub fn label(&self) -> String {
        self.written(if MAC { "Cmd" } else { "Ctrl" }, "Ctrl")
    }

    /// As settings save it, the same on every system: `Ctrl` for the
    /// command key, `Control` for macOS's Control key ([`Chord::parse`]
    /// reads it back).
    pub fn to_setting(self) -> String {
        self.written("Ctrl", "Control")
    }

    fn written(&self, command: &str, control: &str) -> String {
        let mut s = String::new();
        if self.mac_ctrl {
            s = s + control + "+";
        }
        if self.command {
            s = s + command + "+";
        }
        if self.alt {
            s += "Alt+";
        }
        if self.shift {
            s += "Shift+";
        }
        s + key_label(self.key)
    }
}

/// The keys as xcmd comes with them. A command's keys are listed in this
/// order. Cursor and selection keys keep working with Shift held (as
/// Shift+Space selects while extending a range); commands run on their own
/// keys only.
fn defaults() -> Vec<(&'static str, KeyAction)> {
    use CommandId as C;
    use KeyAction::{Extend as E, Move as M, Run as R, Toggle as T};
    let mut keys = vec![
        // The terminal's take Control on macOS too.
        ("Control+`", R(C::ToggleTerminal)),
        ("Control+O", R(C::ExpandTerminal)),
        // Navigation.
        ("Enter", R(C::Open)),
        ("Ctrl+PgDn", R(C::OpenContainer)),
        ("Backspace", R(C::GoUp)),
        ("Ctrl+PgUp", R(C::GoUp)),
        ("Ctrl+L", R(C::GoTo)),
        // As in Explorer.
        ("Alt+←", R(C::Back)),
        ("Alt+→", R(C::Forward)),
        ("Ctrl+R", R(C::Refresh)),
        // The drive menus, as in Total Commander.
        ("Alt+F1", R(C::DrivesLeft)),
        ("Alt+F2", R(C::DrivesRight)),
        // Total Commander's directory hotlist key.
        ("Ctrl+D", R(C::Bookmarks)),
        ("Ctrl+Shift+D", R(C::ToggleBookmark)),
        // Files.
        ("F5", R(C::Copy)),
        ("F6", R(C::Move)),
        ("Shift+F5", R(C::CopyHere)),
        ("Shift+F6", R(C::MoveHere)),
        // Pack and extract, as in Total Commander.
        ("Alt+F5", R(C::Pack)),
        ("Alt+Shift+F5", R(C::PackMove)),
        ("Alt+F9", R(C::Extract)),
        ("Alt+Shift+Enter", R(C::CalcSizes)),
        ("F4", R(C::Edit)),
        ("Shift+F4", R(C::EditNew)),
        ("F7", R(C::NewFolder)),
        ("Ctrl+Shift+F5", R(C::SymbolicLink)),
        ("F2", R(C::Rename)),
        // As in Total Commander; with Shift: undo the last one.
        ("Ctrl+M", R(C::MultiRename)),
        ("Ctrl+Shift+M", R(C::UndoMultiRename)),
        ("F8", R(C::Delete)),
        ("Del", R(C::Delete)),
        ("Shift+F8", R(C::DeletePermanently)),
        ("Shift+Del", R(C::DeletePermanently)),
        // As in Explorer and Total Commander.
        ("Alt+Enter", R(C::Properties)),
        ("Ctrl+Z", R(C::UndoProperties)),
        // Selection.
        ("Ctrl+A", R(C::SelectAll)),
        ("Ctrl+Shift+A", R(C::DeselectAll)),
        // Search and filter.
        ("Ctrl+S", R(C::Search)),
        ("Ctrl+F", R(C::Filter)),
        ("Shift+Enter", R(C::RevealItem)),
        ("Alt+F7", R(C::FindFiles)),
        // Tabs, like browsers.
        ("Ctrl+T", R(C::NewTab)),
        ("Ctrl+↑", R(C::OpenInNewTab)),
        ("Ctrl+W", R(C::CloseTab)),
        ("Ctrl+Shift+T", R(C::ReopenTab)),
        ("Ctrl+Tab", R(C::NextTab)),
        ("Ctrl+Shift+Tab", R(C::PrevTab)),
        ("Ctrl+Shift+PgUp", R(C::MoveTabLeft)),
        ("Ctrl+Shift+PgDn", R(C::MoveTabRight)),
        ("Ctrl+1", R(C::GoToTab(1))),
        ("Ctrl+2", R(C::GoToTab(2))),
        ("Ctrl+3", R(C::GoToTab(3))),
        ("Ctrl+4", R(C::GoToTab(4))),
        ("Ctrl+5", R(C::GoToTab(5))),
        ("Ctrl+6", R(C::GoToTab(6))),
        ("Ctrl+7", R(C::GoToTab(7))),
        ("Ctrl+8", R(C::GoToTab(8))),
        ("Ctrl+9", R(C::GoToTab(9))),
        // Panels.
        ("Tab", R(C::SwitchPanel)),
        ("Ctrl+←", R(C::FolderToLeft)),
        ("Ctrl+→", R(C::FolderToRight)),
        ("Ctrl+U", R(C::SwapPanels)),
    ];
    // Ctrl+H, as in GNOME, KDE and others. On macOS Cmd+H hides the app, so
    // there it is Cmd+Shift+., as in Finder. Alt+. as in Dolphin and
    // Midnight Commander.
    keys.push((if MAC { "Ctrl+Shift+." } else { "Ctrl+H" }, R(C::ToggleHidden)));
    keys.push(("Alt+.", R(C::ToggleHidden)));
    keys.extend([
        // View and compare.
        ("F3", R(C::View)),
        ("Shift+F3", R(C::QuickView)),
        ("Ctrl+F3", R(C::CompareFiles)),
        ("Ctrl+Shift+F3", R(C::CompareFilesInPanels)),
        ("Shift+F2", R(C::Compare)),
        // In compare mode (else Alt+↑ goes up, as in Explorer: see
        // `handle_keys`).
        ("Alt+↓", R(C::NextChangedFile)),
        ("Alt+↑", R(C::PrevChangedFile)),
        // Window.
        ("F1", R(C::ShowPalette)),
        ("Ctrl+P", R(C::ShowPalette)),
        ("Ctrl+Shift+P", R(C::ShowPalette)),
        ("Ctrl+,", R(C::OpenSettings)),
        ("Ctrl+Q", R(C::Quit)),
    ]);
    if MAC {
        // Finder's Get Info.
        keys.push(("Ctrl+I", R(C::Properties)));
    }
    for (key, mv) in
        [("↑", Move::Up), ("↓", Move::Down), ("PgUp", Move::PageUp), ("PgDn", Move::PageDown), ("Home", Move::Home), ("End", Move::End)]
    {
        keys.push((key, M(mv)));
    }
    // Shift+movement selects; Shift with ← / → scrolls as without it.
    keys.extend([
        ("Shift+↑", E(Move::Up)),
        ("Shift+↓", E(Move::Down)),
        ("Shift+PgUp", E(Move::PageUp)),
        ("Shift+PgDn", E(Move::PageDown)),
        ("Shift+Home", E(Move::Home)),
        ("Shift+End", E(Move::End)),
        ("Ctrl+Home", M(Move::Home)),
        ("Ctrl+End", M(Move::End)),
        ("Ctrl+Shift+Home", M(Move::Home)),
        ("Ctrl+Shift+End", M(Move::End)),
        // As in Total Commander, when the columns don't fit.
        ("←", KeyAction::ScrollColumns(-1.0)),
        ("→", KeyAction::ScrollColumns(1.0)),
        ("Shift+←", KeyAction::ScrollColumns(-1.0)),
        ("Shift+→", KeyAction::ScrollColumns(1.0)),
        ("Ins", T(true)),
        ("Shift+Ins", T(true)),
        ("Space", T(false)),
        ("Shift+Space", T(false)),
        ("Esc", KeyAction::Escape),
        ("Shift+Esc", KeyAction::Escape),
    ]);
    keys
}

/// What keys do in the file panels.
pub struct Keymap {
    /// In order: a command's keys are listed so.
    bindings: Vec<(Chord, KeyAction)>,
    actions: HashMap<Chord, KeyAction>,
    /// The names of the user's own commands ([`CommandId::OwnCommand`]).
    own: Vec<String>,
}

impl Default for Keymap {
    fn default() -> Keymap {
        let bindings: Vec<(Chord, KeyAction)> = defaults()
            .into_iter()
            .map(|(key, action)| (Chord::parse(key).unwrap_or_else(|| panic!("default key {key}")), action))
            .collect();
        let actions = bindings.iter().copied().collect();
        Keymap { bindings, actions, own: Vec::new() }
    }
}

impl Keymap {
    /// The default keys with the user's: by command name, the keys that
    /// replace the command's defaults (none: it has no keys). A key the
    /// user gives one command is taken from any other. What can't be used
    /// is skipped and said in the problems returned.
    pub fn new(user: &BTreeMap<String, Vec<String>>) -> (Keymap, Vec<String>) {
        let defaults = Keymap::default();
        let mut bindings = defaults.bindings.clone();
        let mut problems = Vec::new();
        let mut claimed: HashMap<Chord, &str> = HashMap::new();
        for (name, keys) in user {
            let Some(cmd) = CommandId::from_name(name) else {
                problems.push(format!("\"{name}\" is not a command"));
                continue;
            };
            bindings.retain(|(_, a)| *a != KeyAction::Run(cmd));
            for key in keys {
                let Some(chord) = Chord::parse(key) else {
                    problems.push(format!("{name}: \"{key}\" is not a key"));
                    continue;
                };
                if let Some(why) = unbindable(&defaults, chord) {
                    problems.push(format!("{name}: {} {why}", chord.label()));
                    continue;
                }
                if let Some(other) = claimed.insert(chord, name) {
                    problems.push(format!("{} is set for both {other} and {name}; {name} gets it", chord.label()));
                }
                bindings.retain(|(c, _)| *c != chord);
                bindings.push((chord, KeyAction::Run(cmd)));
            }
        }
        let actions = bindings.iter().copied().collect();
        (Keymap { bindings, actions, own: Vec::new() }, problems)
    }

    /// The same with the keys of the user's own commands, which are taken
    /// from any other command that has them.
    pub fn with_own(mut self, commands: &[crate::own_commands::OwnCommand]) -> (Keymap, Vec<String>) {
        let defaults = Keymap::default();
        let mut problems = Vec::new();
        for (i, command) in commands.iter().enumerate() {
            for key in &command.keys {
                let Some(chord) = Chord::parse(key) else {
                    problems.push(format!("{}: \"{key}\" is not a key", command.name));
                    continue;
                };
                if let Some(why) = unbindable(&defaults, chord) {
                    problems.push(format!("{}: {} {why}", command.name, chord.label()));
                    continue;
                }
                self.bindings.retain(|(c, _)| *c != chord);
                self.bindings.push((chord, KeyAction::Run(CommandId::OwnCommand(i))));
            }
        }
        self.actions = self.bindings.iter().copied().collect();
        self.own = commands.iter().map(|c| c.name.clone()).collect();
        (self, problems)
    }

    /// The name of the user's own command number `i`.
    pub fn own_name(&self, i: usize) -> Option<&str> {
        self.own.get(i).map(String::as_str)
    }

    /// Every key that runs a command.
    pub fn command_keys(&self) -> Vec<Chord> {
        self.bindings.iter().filter(|(_, a)| matches!(a, KeyAction::Run(_))).map(|(c, _)| *c).collect()
    }

    /// The command `chord` runs, if it runs one.
    pub fn command_of(&self, chord: Chord) -> Option<CommandId> {
        match self.actions.get(&chord) {
            Some(KeyAction::Run(cmd)) => Some(*cmd),
            _ => None,
        }
    }

    /// What `key` pressed with `m` does.
    pub fn action(&self, key: Key, m: Modifiers) -> Option<KeyAction> {
        self.actions.get(&Chord::from_event(key, m)).copied()
    }

    /// What a key event does: by what `key` is in the keyboard's layout or,
    /// if that does nothing, by its place (`physical`) for the keys that
    /// layouts move: `` ` `` (see [`is_backtick`]), and `.`, which with Shift
    /// can arrive as ">", which has no key of its own.
    pub fn event_action(&self, key: Key, physical: Option<Key>, m: Modifiers) -> Option<KeyAction> {
        self.action(key, m).or_else(|| {
            let place = if is_backtick(key, physical) { Key::Backtick } else { physical.filter(|k| *k == Key::Period)? };
            self.action(place, m)
        })
    }

    /// The keys that run `cmd`, in order.
    pub fn keys_of(&self, cmd: CommandId) -> impl Iterator<Item = Chord> + '_ {
        self.bindings.iter().filter(move |(_, a)| *a == KeyAction::Run(cmd)).map(|(c, _)| *c)
    }
}

/// Whether a key event is the `` ` `` key: by its character, or by its place
/// left of 1, where other layouts have another one (";" on Slovak and Czech
/// ones). Not where that is a key egui zooms with (Hungarian has 0 there).
pub fn is_backtick(key: Key, physical: Option<Key>) -> bool {
    key == Key::Backtick || (physical == Some(Key::Backtick) && !zooms(key))
}

/// The keys egui zooms with, with the command key.
fn zooms(key: Key) -> bool {
    matches!(key, Key::Plus | Key::Equals | Key::Minus | Key::Num0)
}

/// A modifier key itself (egui reports them as keys too, each side apart).
pub fn is_modifier(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::SuperLeft
            | Key::SuperRight
    )
}

/// Why `chord` can't run a command, if it can't (see [`unbindable`]).
pub fn why_not(chord: Chord) -> Option<&'static str> {
    unbindable(&Keymap::default(), chord)
}

/// Sets `cmd`'s keys to `keys` in the user's keys (`[app.keys]`). Other
/// commands of the user's that list one of them lose it (one that only had
/// it by default loses it through the keymap). A command left with its
/// default keys is left out.
pub fn set_keys(user: &mut BTreeMap<String, Vec<String>>, cmd: CommandId, keys: &[Chord]) {
    let Some(name) = cmd.name() else { return };
    let defaults = Keymap::default();
    let is_default = |cmd: CommandId, keys: &[Chord]| defaults.keys_of(cmd).eq(keys.iter().copied());
    user.retain(|other, list| {
        if *other == *name {
            return true;
        }
        list.retain(|k| Chord::parse(k).is_none_or(|c| !keys.contains(&c)));
        // Left with its default keys: no keys of the user's.
        let parsed: Option<Vec<Chord>> = list.iter().map(|k| Chord::parse(k)).collect();
        !matches!((CommandId::from_name(other), parsed), (Some(o), Some(p)) if is_default(o, &p))
    });
    if is_default(cmd, keys) {
        user.remove(name.as_ref());
    } else {
        user.insert(name.into_owned(), keys.iter().map(|k| k.to_setting()).collect());
    }
}

/// Why `chord` can't run a command, if it can't: it moves or selects in
/// the lists, or egui makes it the clipboard's or zoom's, or it types text
/// (which starts a quick search), or is AltGr.
fn unbindable(defaults: &Keymap, chord: Chord) -> Option<&'static str> {
    if is_modifier(chord.key) {
        return Some("is a modifier: it goes with another key");
    }
    if defaults.actions.get(&chord).is_some_and(|a| !matches!(a, KeyAction::Run(_))) {
        return Some("moves or selects in the lists and can't be changed");
    }
    // egui sends these as Copy, Cut and Paste, or zooms with them itself.
    if chord.command && !chord.alt {
        if !chord.shift && matches!(chord.key, Key::C | Key::X | Key::V | Key::Insert) {
            return Some("is the clipboard's");
        }
        if zooms(chord.key) {
            return Some("zooms");
        }
    }
    let plain = !chord.command && !chord.alt && !chord.mac_ctrl;
    let named = matches!(chord.key, Key::Enter | Key::Tab | Key::Backspace | Key::Delete)
        || chord.key.name().strip_prefix('F').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if plain && !named {
        return Some("types text (it starts a quick search)");
    }
    if !MAC && chord.command && chord.alt {
        return Some("is AltGr, which types characters");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(key: Key, command: bool, alt: bool, shift: bool) -> Chord {
        Chord { key, command, alt, shift, mac_ctrl: false }
    }

    #[test]
    fn defaults_parse_and_bind_each_key_once() {
        let mut seen = HashMap::new();
        for (key, action) in defaults() {
            let c = Chord::parse(key).unwrap_or_else(|| panic!("{key}"));
            if let Some(before) = seen.insert(c, action) {
                panic!("{key} bound twice: {before:?} and {action:?}");
            }
        }
    }

    #[test]
    fn backtick_is_found_by_its_place_on_other_layouts() {
        let run = |keymap: &Keymap, key, m| keymap.event_action(key, Some(Key::Backtick), m);
        let toggle = Some(KeyAction::Run(CommandId::ToggleTerminal));
        let keymap = Keymap::default();
        assert_eq!(run(&keymap, Key::Backtick, Modifiers::CTRL), toggle);
        // Slovak and Czech.
        assert_eq!(run(&keymap, Key::Semicolon, Modifiers::CTRL), toggle);
        assert_eq!(run(&keymap, Key::Semicolon, Modifiers::NONE), None);
        assert_eq!(run(&keymap, Key::Semicolon, Modifiers::CTRL | Modifiers::ALT), None);
        // ";" in its US place isn't it.
        assert_eq!(keymap.event_action(Key::Semicolon, Some(Key::Semicolon), Modifiers::CTRL), None);
        // Hungarian: Ctrl+0 resets the zoom.
        assert_eq!(run(&keymap, Key::Num0, Modifiers::CTRL), None);
        // A key of the user's for the character goes first.
        let (keymap, problems) = Keymap::new(&[("new-folder".to_owned(), vec!["Control+;".to_owned()])].into());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(run(&keymap, Key::Semicolon, Modifiers::CTRL), Some(KeyAction::Run(CommandId::NewFolder)));
        // Without its default key, the place does nothing either.
        let (keymap, _) = Keymap::new(&[("toggle-terminal".to_owned(), vec!["Ctrl+J".to_owned()])].into());
        assert_eq!(run(&keymap, Key::Semicolon, Modifiers::CTRL), None);
    }

    #[test]
    fn chords_parse() {
        assert_eq!(Chord::parse("Ctrl+Shift+F5"), Some(chord(Key::F5, true, false, true)));
        assert_eq!(Chord::parse("Alt+←"), Some(chord(Key::ArrowLeft, false, true, false)));
        assert_eq!(Chord::parse("F3"), Some(chord(Key::F3, false, false, false)));
        assert_eq!(Chord::parse("Ctrl++"), Some(chord(Key::Plus, true, false, false)));
        assert_eq!(Chord::parse("+"), Some(chord(Key::Plus, false, false, false)));
        assert_eq!(Chord::parse(" ctrl + shift + a "), Some(chord(Key::A, true, false, true)));
        assert_eq!(Chord::parse("Cmd+PageDown"), Some(chord(Key::PageDown, true, false, false)));
        assert_eq!(Chord::parse("Option+Delete"), Some(chord(Key::Delete, false, true, false)));
        assert_eq!(Chord::parse("Ctrl+`"), Some(chord(Key::Backtick, true, false, false)));
        let control = Chord::parse("Control+O").unwrap();
        assert_eq!((control.command, control.mac_ctrl), (!MAC, MAC));
        for bad in ["", "Ctrl+", "Ctrl+Ctrl+A", "Hyper+A", "F99", "Ctrl+Shift", "AB"] {
            assert_eq!(Chord::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn labels_read_back() {
        assert_eq!(chord(Key::PageUp, true, false, true).label(), if MAC { "Cmd+Shift+PgUp" } else { "Ctrl+Shift+PgUp" });
        assert_eq!(chord(Key::Enter, false, true, true).label(), "Alt+Shift+Enter");
        if !MAC {
            for (key, _) in defaults() {
                let c = Chord::parse(key).unwrap();
                assert_eq!(Chord::parse(&c.label()), Some(c), "{key}");
            }
        }
    }

    #[test]
    fn control_with_cmd_is_cmd() {
        let m = Modifiers { ctrl: true, command: true, ..Default::default() };
        assert_eq!(Chord::from_event(Key::A, m), chord(Key::A, true, false, false));
        // Ctrl alone is the command key outside macOS, Control on macOS.
        let c = Chord::from_event(Key::O, Modifiers::CTRL);
        assert_eq!((c.command, c.mac_ctrl), (!MAC, MAC));
    }

    fn user(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries.iter().map(|(n, keys)| (n.to_string(), keys.iter().map(|k| k.to_string()).collect())).collect()
    }

    fn run(keymap: &Keymap, key: Key, command: bool, alt: bool, shift: bool) -> Option<KeyAction> {
        let m = Modifiers { alt, shift, command, ctrl: command && !MAC, mac_cmd: command && MAC };
        keymap.action(key, m)
    }

    #[test]
    fn user_keys_replace_a_commands_defaults() {
        let (keymap, problems) = Keymap::new(&user(&[("edit", &["F4", "Ctrl+E"]), ("refresh", &[]), ("go-home", &["Alt+Home"])]));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(run(&keymap, Key::E, true, false, false), Some(KeyAction::Run(CommandId::Edit)));
        assert_eq!(run(&keymap, Key::F4, false, false, false), Some(KeyAction::Run(CommandId::Edit)));
        assert_eq!(run(&keymap, Key::R, true, false, false), None, "refresh has no keys");
        assert_eq!(keymap.keys_of(CommandId::Refresh).count(), 0);
        assert_eq!(run(&keymap, Key::Home, false, true, false), Some(KeyAction::Run(CommandId::GoHome)));
        let edit: Vec<Chord> = keymap.keys_of(CommandId::Edit).collect();
        assert_eq!(edit, [Chord::parse("F4").unwrap(), Chord::parse("Ctrl+E").unwrap()]);
        // Untouched commands keep theirs.
        assert_eq!(run(&keymap, Key::F5, false, false, false), Some(KeyAction::Run(CommandId::Copy)));
    }

    #[test]
    fn a_user_key_is_taken_from_its_default_command() {
        let (keymap, problems) = Keymap::new(&user(&[("go-home", &["Ctrl+D"])]));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(run(&keymap, Key::D, true, false, false), Some(KeyAction::Run(CommandId::GoHome)));
        assert_eq!(keymap.keys_of(CommandId::Bookmarks).count(), 0);
        let (keymap, problems) = Keymap::new(&user(&[("edit", &["Ctrl+E"]), ("view", &["Ctrl+E"])]));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("edit") && problems[0].contains("view"), "{problems:?}");
        assert_eq!(run(&keymap, Key::E, true, false, false), Some(KeyAction::Run(CommandId::View)));
        assert_eq!(keymap.keys_of(CommandId::Edit).count(), 0);
    }

    fn chords(keys: &[&str]) -> Vec<Chord> {
        keys.iter().map(|k| Chord::parse(k).unwrap()).collect()
    }

    #[test]
    fn settings_spell_chords_the_same_everywhere() {
        for (key, _) in defaults() {
            let c = Chord::parse(key).unwrap();
            assert_eq!(Chord::parse(&c.to_setting()), Some(c), "{key}");
        }
        assert_eq!(chord(Key::PageUp, true, false, true).to_setting(), "Ctrl+Shift+PgUp");
        let control = Chord { key: Key::O, command: false, alt: false, shift: false, mac_ctrl: true };
        assert_eq!(control.to_setting(), "Control+O");
    }

    #[test]
    fn clipboard_and_zoom_keys_stay_theirs() {
        for key in ["Ctrl+C", "Ctrl+X", "Ctrl+V", "Ctrl+Ins", "Ctrl++", "Ctrl+=", "Ctrl+-", "Ctrl+0", "Ctrl+Shift+-"] {
            assert!(why_not(Chord::parse(key).unwrap()).is_some(), "{key}");
        }
        for key in ["ControlLeft", "Ctrl+ControlRight", "Shift+ShiftLeft", "Alt+AltRight", "SuperLeft"] {
            assert!(why_not(Chord::parse(key).unwrap()).is_some_and(|w| w.contains("modifier")), "{key}");
        }
        for key in ["Ctrl+Shift+C", "Alt+C", "Ctrl+K", "F9", "Ctrl+D"] {
            assert_eq!(why_not(Chord::parse(key).unwrap()), None, "{key}");
        }
    }

    #[test]
    fn set_keys_keeps_only_what_differs() {
        let mut user = BTreeMap::new();
        set_keys(&mut user, CommandId::Edit, &chords(&["F4", "Ctrl+E"]));
        assert_eq!(user, self::user(&[("edit", &["F4", "Ctrl+E"])]));
        // Back to its defaults: left out.
        set_keys(&mut user, CommandId::Edit, &chords(&["F4"]));
        assert!(user.is_empty());
        // No keys at all is kept, as an empty list.
        set_keys(&mut user, CommandId::Refresh, &[]);
        assert_eq!(user, self::user(&[("refresh", &[])]));
    }

    #[test]
    fn set_keys_takes_keys_from_the_users_other_commands() {
        let mut user = self::user(&[("view", &["Ctrl+E", "F3", "Ctrl+J"]), ("future-command", &["Ctrl+E"])]);
        set_keys(&mut user, CommandId::Edit, &chords(&["F4", "Ctrl+E"]));
        assert_eq!(user["view"], ["F3", "Ctrl+J"]);
        assert_eq!(user["future-command"], Vec::<String>::new(), "names this version doesn't know too");
        // Left with its default keys: left out.
        set_keys(&mut user, CommandId::Edit, &chords(&["F4", "Ctrl+J"]));
        assert!(!user.contains_key("view"), "{user:?}");
        // A default key taken by the user's command comes back with a reset.
        let mut user = BTreeMap::new();
        set_keys(&mut user, CommandId::GoHome, &chords(&["Ctrl+D"]));
        let (keymap, _) = Keymap::new(&user);
        assert_eq!(keymap.keys_of(CommandId::Bookmarks).count(), 0);
        set_keys(&mut user, CommandId::Bookmarks, &chords(&["Ctrl+D"]));
        assert!(user.is_empty(), "both back to their defaults: {user:?}");
        let (keymap, problems) = Keymap::new(&user);
        assert!(problems.is_empty());
        assert_eq!(keymap.command_of(Chord::parse("Ctrl+D").unwrap()), Some(CommandId::Bookmarks));
    }

    #[test]
    fn what_cant_be_used_is_skipped_and_said() {
        let (keymap, problems) = Keymap::new(&user(&[
            ("frobnicate", &["Ctrl+E"]),
            ("copy", &["Ctrl+Hyper", "↑", "Space", "A", "Shift+A", "Ctrl+Alt+Q", "F9", "Ctrl+K"]),
        ]));
        assert_eq!(problems.len(), 7 - usize::from(MAC), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("frobnicate")), "{problems:?}");
        let copy: Vec<Chord> = keymap.keys_of(CommandId::Copy).collect();
        let mut expected = vec![Chord::parse("F9").unwrap(), Chord::parse("Ctrl+K").unwrap()];
        if MAC {
            expected.insert(0, Chord::parse("Ctrl+Alt+Q").unwrap());
        }
        assert_eq!(copy, expected);
        // The fixed keys still do what they did.
        assert!(matches!(run(&keymap, Key::ArrowUp, false, false, false), Some(KeyAction::Move(Move::Up))));
        assert_eq!(run(&keymap, Key::Space, false, false, false), Some(KeyAction::Toggle(false)));
        assert_eq!(run(&keymap, Key::E, true, false, false), None);
    }

}
