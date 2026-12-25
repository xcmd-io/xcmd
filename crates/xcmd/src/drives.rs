//! The drive menu lists the places to start from as a tree: a node per
//! plugin, under the name it chooses (local drives, buckets, or other
//! places), and Bookmarks last. Only the node the panel is in starts
//! expanded; a chevron (or → / ←) expands and collapses a node.
//! It opens two ways: from the icon at the left of a panel's path (or
//! Alt+F1 / Alt+F2), where choosing a place shows it in the panel's current
//! tab; and from ▾ right after a tab strip's "+", where it opens it in a new
//! tab. Ctrl+Enter or Ctrl+click does the other; a middle-click always opens
//! a new tab.
//!
//! The places of each plugin are remembered, so the menu shows them at once
//! when it opens again, while the plugins are asked again (a USB stick may
//! have come or gone).

use crate::autoscroll::Area as _;
use eframe::egui::{
    self, accesskit, pos2, vec2, Context, FontId, Id, Key, Margin, Modifiers, Order, Rect, Sense, Stroke,
};
use xcmd_protocol::{root, Root, RootAction};

use crate::panel::ObjectIcon;
use crate::theme::Theme;

const WIDTH: f32 = 320.0;
const ROW_H: f32 = 30.0;
/// A place is indented this far under its node.
const INDENT: f32 = 26.0;
/// The tab strip's font size: a place reads as it will on its tab.
const FONT: f32 = 13.0;

/// The places one plugin offers.
struct Group {
    plugin: usize,
    /// The heading, as the plugin names it (until it answers: its name).
    name: String,
    icon: crate::tabs::RootIcon,
    /// Its places' own icon, if it names one (`root_item_icon`: SQL
    /// Server's servers), as its panel shows them.
    item_icon: Option<ObjectIcon>,
    /// Its paths are this computer's: a network place is a network drive
    /// (another plugin's is a server).
    local: bool,
    /// Its folders group objects, not files (see [`groups_objects`]).
    groupings: bool,
    path: Option<String>,
    places: Vec<Root>,
    /// What the plugin offers to do from its node (New connection…),
    /// shown after its places.
    actions: Vec<RootAction>,
    state: State,
}

/// What a place, a folder or any other item is drawn as, wherever it is
/// named: the drive menu, a tab, the path, a list, a dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlaceIcon {
    /// A folder on this computer (or in an archive on it).
    Folder,
    /// One that isn't: a server's, a phone's, a network drive's.
    RemoteFolder,
    /// A folder that only groups objects (a database's Tables): no files.
    Grouping,
    /// A file, by its name where it is known.
    File,
    /// An archive opened as a folder: its top.
    Archive,
    Drive,
    /// A USB stick.
    Removable,
    /// A drive on a network cable.
    Network,
    /// A disc.
    Optical,
    Home,
    /// A saved connection's server.
    Server,
    /// A set of credentials (an AWS profile).
    Profile,
    /// As the plugin's own panel draws it.
    Object(ObjectIcon),
    /// A plugin's top level (a bookmark of it).
    Top(crate::tabs::RootIcon),
}

/// A folder, or a file.
impl From<bool> for PlaceIcon {
    fn from(is_dir: bool) -> Self {
        if is_dir { Self::Folder } else { Self::File }
    }
}

/// The name [`PlaceIcon::Grouping`] is saved by (the others' are those of
/// the protocol's `item_icon`).
const GROUPING: &str = "group";

impl PlaceIcon {
    /// What a tab showing it is saved with: only a database's icons, which
    /// its path alone doesn't tell.
    pub(crate) fn saved(self) -> Option<&'static str> {
        match self {
            Self::Object(icon) => Some(icon.name()),
            Self::Grouping => Some(GROUPING),
            _ => None,
        }
    }

    pub(crate) fn from_saved(name: &str) -> Option<Self> {
        if name == GROUPING { Some(Self::Grouping) } else { ObjectIcon::from_name(name).map(Self::Object) }
    }
}

/// The plugin's folders hold objects, not files (a database's Tables, a
/// table's Columns): it says what the items of some of them are drawn as.
pub(crate) fn groups_objects(info: &xcmd_protocol::PluginInfo) -> bool {
    info.layouts.iter().any(|l| l.icon.is_some())
}

/// `path` is on a network share by its name (`\\nas\share\docs`).
fn is_unc(path: &str) -> bool {
    path.starts_with(r"\\")
}

/// `path` is `place` or below it (ignoring case, as drives do).
fn is_within(path: &str, place: &str) -> bool {
    let (path, place) = (path.to_lowercase(), place.to_lowercase());
    path == place || path.strip_prefix(&place).is_some_and(|rest| place.ends_with(['/', '\\']) || rest.starts_with(['/', '\\']))
}

impl Group {
    /// What a folder of it is drawn as, that is no place: whether it is on
    /// this computer, or only reached from it.
    fn folder_icon(&self, path: &str) -> PlaceIcon {
        if self.groupings {
            return PlaceIcon::Grouping;
        }
        // (The nearest place decides: a network share mounted under `/`.)
        let place = self.places.iter().filter(|r| is_within(path, &r.path)).max_by_key(|r| r.path.len());
        let network = place.is_some_and(|r| r.kind.as_deref() == Some(root::NETWORK));
        if !self.local || network || is_unc(path) { PlaceIcon::RemoteFolder } else { PlaceIcon::Folder }
    }

    /// The place at `path` (ignoring case and a separator at its end).
    fn place_at(&self, path: &str) -> Option<&Root> {
        let trim = |p: &str| p.trim_end_matches(['/', '\\']).to_lowercase();
        self.places.iter().find(|r| trim(&r.path) == trim(path))
    }

    /// What its place `r` is drawn as, by its kind.
    fn place_icon(&self, r: &Root) -> PlaceIcon {
        if let Some(icon) = self.item_icon {
            return PlaceIcon::Object(icon);
        }
        match r.kind.as_deref() {
            Some(root::DRIVE | root::ROOT) => PlaceIcon::Drive,
            Some(root::REMOVABLE) => PlaceIcon::Removable,
            Some(root::NETWORK) if self.local => PlaceIcon::Network,
            Some(root::NETWORK) => PlaceIcon::Server,
            Some(root::OPTICAL) => PlaceIcon::Optical,
            Some(root::HOME) => PlaceIcon::Home,
            Some(root::PROFILE) => PlaceIcon::Profile,
            _ => self.folder_icon(&r.path),
        }
    }
}

#[derive(PartialEq)]
enum State {
    Loading,
    Done,
    Failed(String),
}

/// A top-level node of the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Node {
    /// The places of a plugin, by its number.
    Plugin(usize),
    Bookmarks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    /// A plugin's node, by group.
    Heading(usize),
    /// The Bookmarks node.
    BookmarksHeading,
    Place(usize, usize),
    /// An action of a plugin's node (group, action).
    Action(usize, usize),
    /// A bookmark, by index.
    Bookmark(usize),
    /// "Add bookmark…", after the bookmarks.
    Toggle,
}

/// A bookmark as the menu shows it.
pub struct BookmarkRow {
    pub name: String,
    /// Its plugin, while that is available (else `unavailable` says why).
    pub plugin: Option<usize>,
    pub path: String,
    /// Shown after the name, dimmed: where it is.
    pub label: String,
    pub unavailable: Option<String>,
}

struct Open {
    side: usize,
    /// The button the menu hangs from: ▾, or the path's icon.
    anchor: Rect,
    /// Opened from ▾: a place chosen opens in a new tab (else in the
    /// current one). The menu hangs right-aligned under ▾, left-aligned
    /// under the path's icon.
    new_tab: bool,
    /// The heading or place lit for the keyboard.
    lit: Option<Row>,
    /// Where the panel is now, to mark its place (and light it first).
    current: (usize, String),
    /// The keyboard is used: lit rows take the focus (for screen readers).
    keyboard: bool,
    /// Reveal a newly selected row without fighting manual scrolling.
    scroll: bool,
    /// Just opened: the click that opened it is not a click outside.
    fresh: bool,
    /// The nodes expanded: at first only the one the panel is in.
    expanded: Vec<Node>,
    /// The light was moved (keys, mouse, Ctrl+D): it stays where it is.
    /// Until then it follows the panel's place as the places arrive.
    moved: bool,
}

pub enum DriveAction {
    /// Show `path` of `plugin` in the side's current tab, or a new one.
    Go { side: usize, plugin: usize, path: String, new_tab: bool },
    Announce(String),
    /// A bookmark whose plugin isn't available was chosen: why.
    Unavailable(String),
    /// Add bookmark…: ask for a folder to bookmark, at first the one `side`
    /// shows.
    AddBookmark { side: usize },
    /// Show the Bookmarks location (where they are renamed and removed) in
    /// the side's current tab, or a new one.
    OpenBookmarks { side: usize, new_tab: bool },
    /// Do `action` of `plugin` (New connection…); what it makes is shown
    /// in the side's current tab, or a new one.
    PluginAction { side: usize, plugin: usize, action: String, new_tab: bool },
}

#[derive(Default)]
pub struct DriveMenu {
    open: Option<Open>,
    groups: Vec<Group>,
    bookmarks: Vec<BookmarkRow>,
    /// The bookmark of the folder the panel shows, if it has one.
    bookmarked: Option<usize>,
}

impl DriveMenu {
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The side whose menu is open.
    pub fn side(&self) -> Option<usize> {
        self.open.as_ref().map(|o| o.side)
    }

    /// The side whose menu is open, and whether it opens new tabs (▾).
    pub fn opened(&self) -> Option<(usize, bool)> {
        self.open.as_ref().map(|o| (o.side, o.new_tab))
    }

    /// Opens the menu of `side` under `anchor`. `current`: the plugin and
    /// path the side shows. `new_tab`: from ▾, a place chosen opens in a
    /// new tab. `on_bookmarks`: the first bookmark lit (Ctrl+D).
    pub fn open(&mut self, side: usize, anchor: Rect, current: (usize, String), new_tab: bool, keyboard: bool, on_bookmarks: bool) {
        let expanded = vec![if on_bookmarks { Node::Bookmarks } else { Node::Plugin(current.0) }];
        self.open = Some(Open { side, anchor, new_tab, lit: None, current, keyboard, scroll: true, fresh: true, expanded, moved: false });
        self.light_current();
        if on_bookmarks {
            let first = if self.bookmarks.is_empty() { Some(Row::Toggle) } else { Some(Row::Bookmark(0)) };
            if let (Some(at), Some(o)) = (first, self.open.as_mut()) {
                o.lit = Some(at);
                o.moved = true;
            }
        }
    }

    /// The panel shows the Bookmarks location: that node is the one
    /// expanded, and lit as the place the panel is in (until the light is
    /// moved, places arriving don't take it). Called after `open`.
    pub fn in_bookmarks(&mut self) {
        if let Some(o) = self.open.as_mut() {
            o.expanded = vec![Node::Bookmarks];
            o.lit = Some(Row::BookmarksHeading);
            o.moved = true;
            o.scroll = true;
        }
    }

    /// The bookmarks to show, and which bookmark is the panel's folder's
    /// (each change replaces the last).
    pub fn set_bookmarks(&mut self, rows: Vec<BookmarkRow>, bookmarked: Option<usize>) {
        self.bookmarks = rows;
        self.bookmarked = bookmarked;
        let n = self.bookmarks.len();
        if let Some(o) = self.open.as_mut() {
            // A removed bookmark's place: the one now there, or the last.
            o.lit = match o.lit {
                Some(Row::Bookmark(i)) if i >= n => Some(if n > 0 { Row::Bookmark(n - 1) } else { Row::Toggle }),
                lit => lit,
            };
        }
        if self.open.as_ref().is_some_and(|o| o.lit.is_none()) {
            self.light_current();
        }
    }

    /// "Add bookmark…" is shown (always, at the end of Bookmarks).
    fn has_toggle(&self) -> bool {
        true
    }

    /// The Bookmarks node is shown (always: it has "Add bookmark…").
    fn has_bookmarks(&self) -> bool {
        true
    }

    pub fn close(&mut self) {
        self.open = None;
    }

    /// Plugin `plugin` (called `name`) is being asked for its places.
    pub fn loading(&mut self, plugin: usize, name: &str) {
        match self.groups.iter_mut().find(|g| g.plugin == plugin) {
            Some(g) => g.state = State::Loading,
            None => {
                self.groups.push(Group { plugin, name: name.to_owned(), icon: crate::tabs::RootIcon::Drive, item_icon: None, local: false, groupings: false, path: None, places: Vec::new(), actions: Vec::new(), state: State::Loading });
                self.groups.sort_by_key(|g| g.plugin);
            }
        }
    }

    /// How plugin `plugin` and its places are drawn, as its `hello` says.
    pub fn set_icons(&mut self, plugin: usize, info: &xcmd_protocol::PluginInfo) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            group.icon = crate::tabs::RootIcon::from_name(info.root_icon.as_deref());
            group.item_icon = info.root_item_icon.as_deref().and_then(ObjectIcon::from_name);
            group.local = info.local;
            group.groupings = groups_objects(info);
        }
    }

    /// The places of plugin `plugin`, by path and name, and what each is
    /// drawn as: for its top level in a panel.
    pub(crate) fn place_icons(&self, plugin: usize) -> Vec<(String, String, PlaceIcon)> {
        self.groups.iter().filter(|g| g.plugin == plugin)
            .flat_map(|g| g.places.iter().map(|r| (r.path.clone(), r.name.clone(), g.place_icon(r))))
            .collect()
    }

    /// Plugin `plugin` has been asked for its places.
    pub(crate) fn knows(&self, plugin: usize) -> bool {
        self.groups.iter().any(|g| g.plugin == plugin)
    }

    /// What the place at `path` of `plugin` is drawn as, if it is one.
    pub(crate) fn place_icon_at(&self, plugin: usize, path: &str) -> Option<PlaceIcon> {
        let g = self.groups.iter().find(|g| g.plugin == plugin)?;
        g.place_at(path).map(|r| g.place_icon(r))
    }

    /// What folder `path` of `plugin` is drawn as, that is no place; `local`
    /// is for a plugin whose places aren't known.
    pub(crate) fn folder_icon(&self, plugin: usize, path: &str, local: bool) -> PlaceIcon {
        match self.groups.iter().find(|g| g.plugin == plugin) {
            Some(g) => g.folder_icon(path),
            None if local && !is_unc(path) => PlaceIcon::Folder,
            None => PlaceIcon::RemoteFolder,
        }
    }

    /// What bookmark `b` is drawn as: a listed place (a drive, a server) as
    /// that place, a plugin's top level as the plugin, any other a folder.
    pub(crate) fn bookmark_icon(&self, b: &BookmarkRow) -> PlaceIcon {
        let Some(g) = self.groups.iter().find(|g| Some(g.plugin) == b.plugin) else { return PlaceIcon::Folder };
        if let Some(r) = g.place_at(&b.path) {
            g.place_icon(r)
        } else if b.path.is_empty() || g.path.as_deref() == Some(b.path.as_str()) {
            PlaceIcon::Top(g.icon)
        } else {
            g.folder_icon(&b.path)
        }
    }

    /// Its places (each answer replaces the last).
    pub fn set(&mut self, plugin: usize, heading: String, path: Option<String>, places: Vec<Root>) {
        // A bookmark (or the toggle row) lit stays lit: plugins' places don't move it.
        let keep = matches!(self.open.as_ref().and_then(|o| o.lit), Some(Row::BookmarksHeading | Row::Bookmark(_) | Row::Toggle | Row::Action(..)));
        let lit_place = self.open.as_ref().and_then(|o| o.lit)
            .and_then(|row| match row {
                Row::Heading(g) => Some((self.groups.get(g)?.plugin, None)),
                Row::Place(g, p) => Some((self.groups.get(g)?.plugin, Some(self.groups.get(g)?.places.get(p)?.path.clone()))),
                Row::Action(..) | Row::BookmarksHeading | Row::Bookmark(_) | Row::Toggle => None,
            });
        if let Some(g) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            if !heading.is_empty() {
                g.name = heading;
            }
            g.path = path;
            g.places = places;
        }
        // Not moved yet: the panel's place, now that it may be listed.
        if self.open.as_ref().is_some_and(|o| !o.moved) {
            self.light_current();
            return;
        }
        if keep {
            return;
        }
        // Keep the same place lit, or light the current one.
        let found = lit_place.and_then(|(plugin, path)| {
            self.groups.iter().enumerate().find_map(|(gi, group)| {
                if group.plugin != plugin { return None; }
                match &path {
                    None => Some(Row::Heading(gi)),
                    Some(path) => group.places.iter().position(|r| r.path == *path).map(|pi| Row::Place(gi, pi)),
                }
            })
        }).filter(|&at| self.shown(at));
        match (found, self.open.is_some()) {
            (Some(at), true) => {
                if let Some(o) = self.open.as_mut() {
                    o.scroll |= o.lit != Some(at);
                    o.lit = Some(at);
                }
            }
            _ => self.light_current(),
        }
    }

    /// What plugin `plugin` offers to do from its node (each answer
    /// replaces the last; none: as before).
    pub fn set_actions(&mut self, plugin: usize, actions: Vec<RootAction>) {
        let Some(gi) = self.groups.iter().position(|g| g.plugin == plugin) else { return };
        let n = actions.len();
        self.groups[gi].actions = actions;
        // An action lit that is no longer there: its node.
        if let Some(o) = self.open.as_mut() {
            if matches!(o.lit, Some(Row::Action(g, a)) if g == gi && a >= n) {
                o.lit = Some(Row::Heading(gi));
            }
        }
    }

    pub fn finished(&mut self, plugin: usize) {
        if let Some(g) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            g.state = State::Done;
        }
    }

    /// Plugin `plugin` is gone from the menu (turned off).
    pub fn forget(&mut self, plugin: usize) {
        self.groups.retain(|g| g.plugin != plugin);
    }

    pub fn failed(&mut self, plugin: usize, message: String) {
        if let Some(g) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            g.state = State::Failed(message);
        }
    }

    /// The place the panel is in: the one whose path is the longest start
    /// of the panel's (ignoring case: drive letters, macOS, Windows).
    fn current_place(&self) -> Option<(usize, usize)> {
        let (plugin, path) = &self.open.as_ref()?.current;
        let path = path.to_lowercase();
        let mut best: Option<((usize, usize), usize)> = None;
        for (gi, g) in self.groups.iter().enumerate().filter(|(_, g)| g.plugin == *plugin) {
            for (pi, r) in g.places.iter().enumerate() {
                let p = r.path.to_lowercase();
                let inside = path == p
                    || (path.starts_with(&p)
                        && (p.ends_with(['/', '\\']) || path[p.len()..].starts_with(['/', '\\'])));
                if inside && best.is_none_or(|(_, len)| p.len() > len) {
                    best = Some(((gi, pi), p.len()));
                }
            }
        }
        best.map(|(at, _)| at)
    }

    fn light_current(&mut self) {
        let at = self.current_place().map(|(g, p)| Row::Place(g, p)).or_else(|| {
            let plugin = self.open.as_ref()?.current.0;
            self.groups.iter().position(|g| g.plugin == plugin).map(Row::Heading)
        }).filter(|&at| self.shown(at)).or_else(|| self.all().next());
        if let Some(o) = self.open.as_mut() {
            o.scroll |= o.lit != at;
            o.lit = at;
        }
    }

    /// Every row, shown or in a collapsed node, in menu order: each
    /// plugin's node and places, then the Bookmarks node, the bookmarks and
    /// the toggle row.
    fn every(&self) -> impl Iterator<Item = Row> + '_ {
        self.groups.iter().enumerate().flat_map(|(gi, g)| {
            std::iter::once(Row::Heading(gi))
                .chain((0..g.places.len()).map(move |pi| Row::Place(gi, pi)))
                .chain((0..g.actions.len()).map(move |ai| Row::Action(gi, ai)))
        })
        .chain(self.has_bookmarks().then_some(Row::BookmarksHeading))
        .chain((0..self.bookmarks.len()).map(Row::Bookmark))
        .chain(self.has_toggle().then_some(Row::Toggle))
    }

    /// The rows shown, in menu order: the nodes, and the rows of those
    /// expanded.
    fn all(&self) -> impl Iterator<Item = Row> + '_ {
        self.every().filter(|&row| self.shown(row))
    }

    /// The node `row` is (or is in).
    fn node_of(&self, row: Row) -> Option<Node> {
        match row {
            Row::Heading(g) | Row::Place(g, _) | Row::Action(g, _) => Some(Node::Plugin(self.groups.get(g)?.plugin)),
            Row::BookmarksHeading | Row::Bookmark(_) | Row::Toggle => Some(Node::Bookmarks),
        }
    }

    /// The row of node `node`.
    fn heading_of(&self, node: Node) -> Option<Row> {
        match node {
            Node::Plugin(p) => self.groups.iter().position(|g| g.plugin == p).map(Row::Heading),
            Node::Bookmarks => self.has_bookmarks().then_some(Row::BookmarksHeading),
        }
    }

    fn is_heading(row: Row) -> bool {
        matches!(row, Row::Heading(_) | Row::BookmarksHeading)
    }

    fn is_expanded(&self, node: Node) -> bool {
        self.open.as_ref().is_some_and(|o| o.expanded.contains(&node))
    }

    /// Node `node` has rows to show when expanded.
    fn has_children(&self, node: Node) -> bool {
        match node {
            Node::Plugin(p) => self.groups.iter().any(|g| g.plugin == p && (!g.places.is_empty() || !g.actions.is_empty())),
            Node::Bookmarks => self.has_bookmarks(),
        }
    }

    /// `row` is shown: a node, or in an expanded one.
    fn shown(&self, row: Row) -> bool {
        Self::is_heading(row) || self.node_of(row).is_some_and(|n| self.is_expanded(n))
    }

    /// Expands or collapses `node`; collapsing it moves the light from a
    /// row in it to the node.
    fn set_expanded(&mut self, node: Node, on: bool) {
        let heading = self.heading_of(node);
        let lit_inside = self.open.as_ref().and_then(|o| o.lit).is_some_and(|l| !Self::is_heading(l) && self.node_of(l) == Some(node));
        let Some(o) = self.open.as_mut() else { return };
        o.expanded.retain(|&n| n != node);
        if on {
            o.expanded.push(node);
        } else if lit_inside {
            o.lit = heading;
            o.moved = true;
            o.scroll = true;
        }
    }

    fn toggle(&mut self, node: Node) {
        let on = !self.is_expanded(node);
        self.set_expanded(node, on);
    }

    /// → : expands the lit node, or goes to its first row when it is.
    fn right(&mut self) {
        let Some(at) = self.open.as_ref().and_then(|o| o.lit) else { return };
        let Some(node) = self.node_of(at).filter(|_| Self::is_heading(at)) else { return };
        if !self.has_children(node) {
            return;
        }
        if self.is_expanded(node) {
            let first = self.all().skip_while(|&r| r != at).nth(1);
            if let (Some(first), Some(o)) = (first, self.open.as_mut()) {
                o.lit = Some(first);
                o.moved = true;
            }
        } else {
            self.set_expanded(node, true);
        }
        if let Some(o) = self.open.as_mut() {
            o.keyboard = true;
            o.scroll = true;
        }
    }

    /// ← : collapses the lit node, or goes from a row to its node.
    fn left(&mut self) {
        let Some(at) = self.open.as_ref().and_then(|o| o.lit) else { return };
        let Some(node) = self.node_of(at) else { return };
        if Self::is_heading(at) {
            self.set_expanded(node, false);
        } else if let (Some(h), Some(o)) = (self.heading_of(node), self.open.as_mut()) {
            o.lit = Some(h);
            o.moved = true;
        }
        if let Some(o) = self.open.as_mut() {
            o.keyboard = true;
            o.scroll = true;
        }
    }

    /// Enter on `at`: a node with no place of its own (a plugin without a
    /// root) expands or collapses; anything else is chosen (Bookmarks: the
    /// Bookmarks location).
    fn enter(&mut self, at: Row, other: bool) -> Option<DriveAction> {
        let rootless = match at {
            Row::Heading(g) => self.groups.get(g).is_some_and(|g| g.path.is_none()),
            _ => false,
        };
        if rootless {
            if let Some(node) = self.node_of(at) {
                self.toggle(node);
            }
            return None;
        }
        self.go(at, other)
    }

    /// ↑ / ↓ / Home / End: `step` places on, wrapping round (`isize::MIN`:
    /// the first, `isize::MAX`: the last).
    fn step(&mut self, step: isize) {
        let all: Vec<Row> = self.all().collect();
        if all.is_empty() {
            return;
        }
        let Some(o) = self.open.as_mut() else { return };
        let n = all.len() as isize;
        let at = o.lit.and_then(|l| all.iter().position(|&a| a == l)).map(|i| i as isize);
        let next = match (step, at) {
            (isize::MIN, _) => 0,
            (isize::MAX, _) => n - 1,
            (s, Some(i)) => (i + s).rem_euclid(n),
            (s, None) => if s > 0 { 0 } else { n - 1 },
        };
        o.lit = Some(all[next as usize]);
        o.moved = true;
        o.keyboard = true;
        o.scroll = true;
    }

    /// A letter typed: the places whose name starts with it (`c` for `C:`).
    /// One: chosen at once, as in Total Commander's Alt+F1; several: the
    /// next of them is lit.
    fn letter(&mut self, c: char) -> Option<Row> {
        let c = c.to_lowercase().next()?;
        // Collapsed nodes' places too: `c` chooses C: wherever it is.
        let hits: Vec<Row> = self
            .every()
            .filter(|row| match *row {
                Row::Heading(g) => self.groups[g].path.is_some() && self.groups[g].name.to_lowercase().starts_with(c),
                Row::BookmarksHeading => "bookmarks".starts_with(c),
                Row::Place(g, p) => self.groups[g].places[p].name.to_lowercase().starts_with(c),
                Row::Action(..) => false,
                Row::Bookmark(b) => self.bookmarks[b].name.to_lowercase().starts_with(c),
                Row::Toggle => false,
            })
            .collect();
        let o = self.open.as_mut()?;
        o.keyboard = true;
        match hits.len() {
            0 => None,
            1 => Some(hits[0]),
            _ => {
                let after = o.lit.and_then(|l| hits.iter().position(|&h| h == l)).map_or(0, |i| (i + 1) % hits.len());
                let at = hits[after];
                o.lit = Some(at);
                o.moved = true;
                o.scroll = true;
                // Its node opens to show it.
                if let Some(node) = self.node_of(at).filter(|_| !Self::is_heading(at)) {
                    self.set_expanded(node, true);
                }
                None
            }
        }
    }

    fn destination(&self, row: Row) -> Option<(usize, &str)> {
        let (g, path) = match row {
            Row::Heading(g) => (self.groups.get(g)?, self.groups.get(g)?.path.as_deref()?),
            Row::Place(g, p) => (self.groups.get(g)?, self.groups.get(g)?.places.get(p)?.path.as_str()),
            Row::Bookmark(b) => {
                let b = self.bookmarks.get(b)?;
                return Some((b.plugin?, b.path.as_str()));
            }
            Row::Toggle | Row::BookmarksHeading | Row::Action(..) => return None,
        };
        Some((g.plugin, path))
    }

    /// Chooses row `at`; `other`: Ctrl held, so the current tab where the
    /// menu opens new tabs and the other way round.
    fn go(&mut self, at: Row, other: bool) -> Option<DriveAction> {
        let new_tab = self.open.as_ref()?.new_tab != other;
        self.go_to(at, new_tab, false)
    }

    /// Chooses row `at`: shows it in a new tab, or in the other panel
    /// (Shift+Enter) rather than this one.
    fn go_to(&mut self, at: Row, new_tab: bool, other_panel: bool) -> Option<DriveAction> {
        let side = self.open.as_ref()?.side;
        if at == Row::Toggle {
            self.close();
            return Some(DriveAction::AddBookmark { side });
        }
        if at == Row::BookmarksHeading {
            self.close();
            let side = if other_panel { 1 - side } else { side };
            return Some(DriveAction::OpenBookmarks { side, new_tab });
        }
        if let Row::Action(g, a) = at {
            let group = self.groups.get(g)?;
            let (plugin, action) = (group.plugin, group.actions.get(a)?.id.clone());
            self.close();
            let side = if other_panel { 1 - side } else { side };
            return Some(DriveAction::PluginAction { side, plugin, action, new_tab });
        }
        if let Row::Bookmark(b) = at {
            if let Some(why) = self.bookmarks.get(b)?.unavailable.clone() {
                return Some(DriveAction::Unavailable(why));
            }
        }
        let (plugin, path) = self.destination(at)?;
        let side = if other_panel { 1 - side } else { side };
        let action = DriveAction::Go { side, plugin, path: path.to_owned(), new_tab };
        self.close();
        Some(action)
    }

    /// Draws the open menu and handles its keys and clicks.
    pub fn show(&mut self, ctx: &Context, theme: &Theme) -> Vec<DriveAction> {
        let mut actions = Vec::new();
        let Some(o) = self.open.as_ref() else { return actions };
        if o.fresh {
            actions.push(DriveAction::Announce(format!(
                "{} panel: {}",
                if o.side == 0 { "Left" } else { "Right" },
                if o.new_tab { "open a drive or place in a new tab" } else { "drives and places" },
            )));
            // Leave the panel's cursor row, which holds the focus.
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }

        // Keys with a modifier first: a key asked for without one also
        // takes it with Alt or Shift held.
        // (The app drops whatever keys the menu leaves: see `drive_menu`.)
        let shift_enter = ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter));
        if shift_enter {
            if let Some(at) = self.open.as_ref().and_then(|o| o.lit) {
                actions.extend(self.go_to(at, false, true));
                return actions;
            }
        }

        // Keys.
        let (left, right) = ctx.input_mut(|i| {
            (i.count_and_consume_key(Modifiers::NONE, Key::ArrowLeft), i.count_and_consume_key(Modifiers::NONE, Key::ArrowRight))
        });
        for _ in 0..left {
            self.left();
        }
        for _ in 0..right {
            self.right();
        }
        let (up, down, home, end, enter, ctrl_enter, escape, tab, letters) = ctx.input_mut(|i| {
            let mut letters = Vec::new();
            i.events.retain(|e| match e {
                egui::Event::Text(t) => {
                    letters.extend(t.chars().filter(|c| c.is_alphanumeric()));
                    false
                }
                _ => true,
            });
            (
                i.count_and_consume_key(Modifiers::NONE, Key::ArrowUp),
                i.count_and_consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::Home) || i.consume_key(Modifiers::NONE, Key::PageUp),
                i.consume_key(Modifiers::NONE, Key::End) || i.consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Space),
                i.consume_key(Modifiers::COMMAND, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
                i.consume_key(Modifiers::NONE, Key::Tab),
                letters,
            )
        });
        for _ in 0..up {
            self.step(-1);
        }
        for _ in 0..down {
            self.step(1);
        }
        if home {
            self.step(isize::MIN);
        }
        if end {
            self.step(isize::MAX);
        }
        for c in letters {
            if let Some(at) = self.letter(c) {
                actions.extend(self.go(at, false));
                return actions;
            }
        }
        let lit = self.open.as_ref().and_then(|o| o.lit);
        if enter || ctrl_enter {
            if let Some(at) = lit {
                actions.extend(self.enter(at, ctrl_enter));
                if !self.is_open() {
                    return actions;
                }
            }
        }
        if escape || tab {
            self.close();
            return actions;
        }

        // The menu.
        let Some(o) = self.open.as_mut() else { return actions };
        let fresh = std::mem::replace(&mut o.fresh, false);
        let scroll = std::mem::replace(&mut o.scroll, false);
        let (anchor, keyboard, side, default_new_tab) = (o.anchor, o.keyboard, o.side, o.new_tab);
        let expanded = o.expanded.clone();
        let screen = ctx.viewport_rect();
        let max_height = (screen.bottom() - anchor.bottom() - 24.0).max(100.0);
        // Hangs from ▾ with its right edge under ▾'s, as in Windows Terminal;
        // from the path's icon with its left edge under the icon's.
        let x = if default_new_tab { anchor.right() - WIDTH } else { anchor.left() };
        let x = x.min(screen.right() - WIDTH - 8.0).max(screen.left() + 8.0);
        let current = self.current_place();
        let mut chosen: Option<(Row, bool)> = None;
        let mut toggled: Option<Node> = None;
        let mut hovered: Option<Row> = None;
        let menu_id = Id::unique(("xcmd-drive-menu", side));
        let area = egui::Area::new(Id::unique("xcmd-drive-menu-area"))
            .order(Order::Foreground)
            .fixed_pos(pos2(x, anchor.bottom() + 2.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(theme.raised).corner_radius(10).inner_margin(Margin::same(6)).show(ui, |ui| {
                    ui.set_width(WIDTH - 12.0);
                    // ScrollArea also respects the parent Area's cached available height.
                    ui.set_max_height(max_height);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ctx.accesskit_node_builder(menu_id, |b| {
                        b.set_role(accesskit::Role::Menu);
                        let panel = if side == 0 { "Left panel" } else { "Right panel" };
                        b.set_label(if default_new_tab { format!("{panel}: open a drive or place in a new tab") } else { format!("{panel}: drives and places") });
                    });
                    ui.scope_builder(egui::UiBuilder::new().accessibility_parent(menu_id), |ui| {
                      egui::ScrollArea::vertical().max_height(max_height).show_autoscroll(ui, |ui| {
                        let click = |resp: &egui::Response, ui: &egui::Ui| {
                            if resp.middle_clicked() { Some(true) } else { resp.clicked().then(|| default_new_tab != ui.input(|i| i.modifiers.command)) }
                        };
                        for (gi, g) in self.groups.iter().enumerate() {
                            let at = Row::Heading(gi);
                            let node = Node::Plugin(g.plugin);
                            let open = expanded.contains(&node);
                            let children = !g.places.is_empty() || !g.actions.is_empty();
                            let selected = lit == Some(at);
                            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                            let chev = ui.interact(chevron_rect(rect), resp.id.with("chevron"), if children { Sense::click() } else { Sense::hover() });
                            let hover = resp.hovered() || chev.hovered();
                            if hover { hovered = Some(at); }
                            let error = match &g.state { State::Failed(msg) => Some(format!("Error: {msg}")), _ => None };
                            // Collapsed with the panel's place inside: said, for screen readers.
                            let has_current = !open && current.is_some_and(|(cg, _)| cg == gi);
                            let elided = node_row(ui, theme, rect, &g.name, error.as_deref(), g.icon, g.state == State::Loading,
                                children.then_some(open), selected || hover, selected && keyboard);
                            if selected && keyboard { resp.request_focus(); }
                            if selected && scroll { resp.scroll_to_me(None); }
                            let mut spoken = g.name.clone();
                            if let Some(e) = &error { spoken.push_str(&format!(", {e}")); }
                            if has_current { spoken.push_str(", current"); }
                            ctx.accesskit_node_builder(resp.id, |b| {
                                b.set_role(accesskit::Role::MenuItem);
                                b.set_label(spoken.clone());
                                if children { b.set_expanded(open); }
                                b.add_action(accesskit::Action::Click);
                            });
                            if elided { resp.clone().on_hover_text(spoken); }
                            if chev.clicked() {
                                toggled = Some(node);
                            } else if g.path.is_none() {
                                // No root to go to: a click anywhere expands or collapses.
                                if resp.clicked() && children { toggled = Some(node); }
                            } else if let Some(new_tab) = click(&resp, &*ui) {
                                chosen = Some((at, new_tab));
                            }
                            if !open {
                                continue;
                            }
                            for (pi, r) in g.places.iter().enumerate() {
                                let at = Row::Place(gi, pi);
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                                let lit = lit == Some(at);
                                if resp.hovered() {
                                    hovered = Some(at);
                                }
                                let elided = place_row(ui, theme, indented(rect), r, g.place_icon(r), lit || resp.hovered(), lit && keyboard, false);
                                if lit && keyboard {
                                    resp.request_focus();
                                }
                                if lit && scroll { resp.scroll_to_me(None); }
                                let spoken = match &r.label {
                                    Some(l) => format!("{}, {l}", r.name),
                                    None => r.name.clone(),
                                };
                                let is_current = current == Some((gi, pi));
                                ctx.accesskit_node_builder(resp.id, |b| {
                                    b.set_role(accesskit::Role::MenuItem);
                                    b.set_label(if is_current { format!("{spoken}, current") } else { spoken.clone() });
                                    b.add_action(accesskit::Action::Click);
                                });
                                if elided {
                                    resp.clone().on_hover_text(spoken);
                                }
                                if let Some(new_tab) = click(&resp, &*ui) {
                                    chosen = Some((at, new_tab));
                                }
                            }
                            // What the plugin offers to do, after its places.
                            for (ai, a) in g.actions.iter().enumerate() {
                                let at = Row::Action(gi, ai);
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                                let lit = lit == Some(at);
                                if resp.hovered() {
                                    hovered = Some(at);
                                }
                                action_row(ui, theme, indented(rect), &a.title, false, lit || resp.hovered(), lit && keyboard);
                                if lit && keyboard {
                                    resp.request_focus();
                                }
                                if lit && scroll { resp.scroll_to_me(None); }
                                ctx.accesskit_node_builder(resp.id, |b| {
                                    b.set_role(accesskit::Role::MenuItem);
                                    b.set_label(a.title.clone());
                                    b.add_action(accesskit::Action::Click);
                                });
                                if let Some(new_tab) = click(&resp, &*ui) {
                                    chosen = Some((at, new_tab));
                                }
                            }
                        }
                        // The bookmarks, last.
                        if self.has_bookmarks() {
                            let at = Row::BookmarksHeading;
                            let open = expanded.contains(&Node::Bookmarks);
                            let selected = lit == Some(at);
                            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                            let chev = ui.interact(chevron_rect(rect), resp.id.with("chevron"), Sense::click());
                            let hover = resp.hovered() || chev.hovered();
                            if hover { hovered = Some(at); }
                            let has_current = !open && self.bookmarked.is_some();
                            node_row(ui, theme, rect, "Bookmarks", None, crate::tabs::RootIcon::Bookmark, false,
                                Some(open), selected || hover, selected && keyboard);
                            if selected && keyboard { resp.request_focus(); }
                            if selected && scroll { resp.scroll_to_me(None); }
                            ctx.accesskit_node_builder(resp.id, |b| {
                                b.set_role(accesskit::Role::MenuItem);
                                b.set_label(if has_current { "Bookmarks, current" } else { "Bookmarks" });
                                b.set_expanded(open);
                                b.add_action(accesskit::Action::Click);
                            });
                            // The chevron expands it; its name opens the
                            // Bookmarks location, as a plugin's opens its root.
                            if chev.clicked() {
                                toggled = Some(Node::Bookmarks);
                            } else if let Some(new_tab) = click(&resp, &*ui) {
                                chosen = Some((at, new_tab));
                            }
                        }
                        if self.has_bookmarks() && expanded.contains(&Node::Bookmarks) {
                            for (bi, b) in self.bookmarks.iter().enumerate() {
                                let at = Row::Bookmark(bi);
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                                let lit = lit == Some(at);
                                if resp.hovered() {
                                    hovered = Some(at);
                                }
                                let r = Root { path: b.path.clone(), name: b.name.clone(), label: Some(b.label.clone()), kind: None };
                                let is_current = self.bookmarked == Some(bi);
                                let dim = b.unavailable.is_some();
                                let elided = place_row(ui, theme, indented(rect), &r, self.bookmark_icon(b), lit || resp.hovered(), lit && keyboard, dim);
                                if lit && keyboard {
                                    resp.request_focus();
                                }
                                if lit && scroll { resp.scroll_to_me(None); }
                                let mut spoken = format!("{}, {}", b.name, b.label);
                                if is_current {
                                    spoken.push_str(", current");
                                }
                                if let Some(why) = &b.unavailable {
                                    spoken.push_str(&format!(", unavailable: {why}"));
                                }
                                ctx.accesskit_node_builder(resp.id, |n| {
                                    n.set_role(accesskit::Role::MenuItem);
                                    n.set_label(spoken.clone());
                                    n.add_action(accesskit::Action::Click);
                                });
                                match &b.unavailable {
                                    Some(why) => { resp.clone().on_hover_text(format!("{spoken}\n{why}")); }
                                    None if elided => { resp.clone().on_hover_text(spoken); }
                                    None => {}
                                }
                                if let Some(new_tab) = click(&resp, &*ui) {
                                    chosen = Some((at, new_tab));
                                }
                            }
                            if self.has_toggle() {
                                let at = Row::Toggle;
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                                let lit = lit == Some(at);
                                if resp.hovered() {
                                    hovered = Some(at);
                                }
                                let text = "Add bookmark…";
                                action_row(ui, theme, indented(rect), text, false, lit || resp.hovered(), lit && keyboard);
                                if lit && keyboard {
                                    resp.request_focus();
                                }
                                if lit && scroll { resp.scroll_to_me(None); }
                                ctx.accesskit_node_builder(resp.id, |n| {
                                    n.set_role(accesskit::Role::MenuItem);
                                    n.set_label(format!("{text} (Ctrl+Shift+D)"));
                                    n.add_action(accesskit::Action::Click);
                                });
                                if resp.clicked() {
                                    chosen = Some((at, false));
                                }
                            }
                        }
                      });
                    });
                });
            });
        if let Some(at) = hovered {
            if let Some(o) = self.open.as_mut() {
                if ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
                    o.lit = Some(at);
                    o.moved = true;
                    o.keyboard = false;
                }
            }
        }
        if let Some(node) = toggled {
            self.toggle(node);
        }
        if let Some((at, new_tab)) = chosen {
            actions.extend(self.go_to(at, new_tab, false));
            return actions;
        }
        // A click outside closes it (not the one that opened it, on ▾ or
        // the path's icon).
        let outside = ctx.input(|i| {
            i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p) && !anchor.contains(p))
        });
        if outside && !fresh {
            self.close();
        }
        actions
    }
}

/// Where a node's chevron is, in its row `rect`: a click there expands or
/// collapses it.
fn chevron_rect(rect: Rect) -> Rect {
    Rect::from_min_size(rect.min, vec2(22.0, rect.height()))
}

/// A row in a node: `rect` moved right by [`INDENT`].
fn indented(rect: Rect) -> Rect {
    Rect::from_min_max(pos2(rect.left() + INDENT, rect.top()), rect.max)
}

/// A node: its chevron (`expanded`: None when it has no rows to show), its
/// root icon, its name and a dim `label` after it (an error), a spinner
/// while `loading`. Returns whether the text was shortened to fit.
#[allow(clippy::too_many_arguments)]
fn node_row(ui: &egui::Ui, theme: &Theme, rect: Rect, text: &str, label: Option<&str>, icon: crate::tabs::RootIcon, loading: bool,
    expanded: Option<bool>, lit: bool, focused: bool) -> bool {
    let p = ui.painter();
    if lit {
        theme.fill(p, rect, 6.0, theme.selection);
    }
    if focused {
        p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    let cy = rect.center().y;
    if let Some(open) = expanded {
        let c = pos2(rect.left() + 11.0, cy);
        let stroke = Stroke::new(1.4_f32, theme.muted);
        let points = if open {
            [c + vec2(-3.5, -1.75), c + vec2(0.0, 1.75), c + vec2(3.5, -1.75)]
        } else {
            [c + vec2(-1.75, -3.5), c + vec2(1.75, 0.0), c + vec2(-1.75, 3.5)]
        };
        p.line_segment([points[0], points[1]], stroke);
        p.line_segment([points[1], points[2]], stroke);
    }
    crate::tabs::root_icon(p, pos2(rect.left() + 18.0 + INDENT - 16.0, cy), theme.file_icon, icon);
    let x = rect.left() + 34.0 + INDENT - 16.0;
    let mut right = rect.right() - 10.0;
    if loading {
        crate::panel::spinner(p, pos2(right - 6.0, cy), 4.5, theme.accent, ui.input(|i| i.time));
        ui.ctx().request_repaint_after(crate::system::spinner_frame());
        right -= 18.0;
    }
    let name = crate::panel::elide_end(ui, text, FontId::proportional(FONT), theme.text, (right - x).max(0.0));
    let mut elided = name.elided;
    let label_x = x + name.size().x + 10.0;
    let clip = Rect::from_min_max(pos2(x, rect.top()), pos2(right.max(x), rect.bottom()));
    p.with_clip_rect(clip).galley(pos2(x, cy - name.size().y / 2.0), name, theme.text);
    if let Some(label) = label {
        if label_x < right {
            let g = crate::panel::elide_end(ui, label, FontId::proportional(FONT), theme.error, right - label_x);
            elided |= g.elided;
            let clip = Rect::from_min_max(pos2(label_x, rect.top()), pos2(right, rect.bottom()));
            p.with_clip_rect(clip).galley(pos2(label_x, cy - g.size().y / 2.0), g, theme.error);
        } else {
            elided = true;
        }
    }
    elided
}

/// The + of an action that adds something ("Add bookmark…", "New column
/// set…"), centered at `c`.
pub(crate) fn plus_mark(p: &egui::Painter, c: egui::Pos2, theme: &Theme) {
    let stroke = Stroke::new(1.4_f32, theme.muted);
    p.line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], stroke);
    p.line_segment([c - vec2(0.0, 5.0), c + vec2(0.0, 5.0)], stroke);
}

/// "Add bookmark…" (or, `remove`, a removal): a + or − where
/// places have their icon.
fn action_row(ui: &egui::Ui, theme: &Theme, rect: Rect, text: &str, remove: bool, lit: bool, focused: bool) {
    let p = ui.painter();
    if lit {
        theme.fill(p, rect, 6.0, theme.selection);
    }
    if focused {
        p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    let c = pos2(rect.left() + 18.0, rect.center().y);
    if remove {
        p.line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], Stroke::new(1.4_f32, theme.muted));
    } else {
        plus_mark(p, c, theme);
    }
    let x = rect.left() + 34.0;
    let g = crate::panel::elide_end(ui, text, FontId::proportional(FONT), theme.text, (rect.right() - 10.0 - x).max(0.0));
    p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, theme.text);
}

/// Draws `icon` centered on `c`, in the lines of the headings' icons
/// (folders and a plugin's own icons as the panels draw them).
pub(crate) fn place_icon(p: &egui::Painter, c: egui::Pos2, theme: &Theme, icon: PlaceIcon) {
    use egui::{Shape, StrokeKind::Middle};
    let color = theme.file_icon;
    let stroke = Stroke::new(1.2_f32, color);
    match icon {
        PlaceIcon::Folder => crate::panel::folder_icon(p, c, theme.folder, theme.folder_edge),
        // A smaller folder, on the cable a network drive has.
        PlaceIcon::RemoteFolder => {
            crate::panel::folder_shape(p, Rect::from_min_max(c + vec2(-7.0, -5.0), c + vec2(7.0, 2.5)), theme.folder, theme.folder_edge);
            p.vline(c.x, c.y + 2.5..=c.y + 5.5, stroke);
            p.hline(c.x - 7.0..=c.x + 7.0, c.y + 5.5, stroke);
            p.circle_filled(c + vec2(0.0, 5.5), 1.9, color);
        }
        // The outline of a folder, in the lines of the other icons.
        PlaceIcon::Grouping => {
            // Its round corners (center, and the angle each starts at); the
            // tab's slope comes after the first.
            let corner = |x: f32, y: f32, from: f32| {
                (0..=4).map(move |i| (from + 22.5 * i as f32).to_radians()).map(move |a| c + vec2(x + 1.8 * a.cos(), y + 1.8 * a.sin()))
            };
            let outline = corner(-5.2, -4.2, 180.0)
                .chain([c + vec2(-2.4, -6.0), c + vec2(-0.9, -4.0)])
                .chain(corner(5.2, -2.2, 270.0))
                .chain(corner(5.2, 4.2, 0.0))
                .chain(corner(-5.2, 4.2, 90.0));
            p.add(Shape::closed_line(outline.collect(), stroke));
        }
        PlaceIcon::File => crate::panel::item_icon(p, c, theme, "", false),
        PlaceIcon::Archive => crate::panel::zip_icon(p, c, theme.accent),
        PlaceIcon::Object(icon) => crate::panel::object_icon(p, c, theme, icon),
        PlaceIcon::Top(icon) => crate::tabs::root_icon(p, c, color, icon),
        PlaceIcon::Drive => crate::tabs::drive_icon(p, c, color),
        // A stick standing on its body, its plug with two contacts up.
        PlaceIcon::Removable => {
            p.rect_stroke(Rect::from_min_max(c + vec2(-4.0, -1.5), c + vec2(4.0, 6.5)), 1.5, stroke, Middle);
            p.add(Shape::line(vec![c + vec2(-2.75, -1.5), c + vec2(-2.75, -6.5), c + vec2(2.75, -6.5), c + vec2(2.75, -1.5)], stroke));
            for x in [-1.1, 1.1] {
                p.rect_filled(Rect::from_center_size(c + vec2(x, -4.2), vec2(1.1, 1.4)), 0.0, color);
            }
        }
        PlaceIcon::Network => crate::tabs::root_icon(p, c, color, crate::tabs::RootIcon::Network),
        PlaceIcon::Optical => {
            p.circle_stroke(c, 6.5, stroke);
            p.circle_stroke(c, 1.8, stroke);
        }
        // A roof with eaves over the walls, and a door.
        PlaceIcon::Home => {
            p.add(Shape::line(vec![c + vec2(-7.0, 0.0), c + vec2(0.0, -6.5), c + vec2(7.0, 0.0)], stroke));
            p.add(Shape::line(vec![c + vec2(-5.0, -1.5), c + vec2(-5.0, 6.0), c + vec2(5.0, 6.0), c + vec2(5.0, -1.5)], stroke));
            p.add(Shape::line(vec![c + vec2(-1.5, 6.0), c + vec2(-1.5, 2.0), c + vec2(1.5, 2.0), c + vec2(1.5, 6.0)], stroke));
        }
        // Two units of a rack, each with its light.
        PlaceIcon::Server => {
            for y in [-3.25, 3.25] {
                let unit = Rect::from_center_size(c + vec2(0.0, y), vec2(13.0, 5.5));
                p.rect_stroke(unit, 1.5, stroke, Middle);
                p.circle_filled(pos2(unit.left() + 3.0, unit.center().y), 1.1, color);
                p.hline(unit.left() + 6.0..=unit.right() - 2.5, unit.center().y, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
            }
        }
        // A person: head and shoulders.
        PlaceIcon::Profile => {
            p.circle_stroke(c - vec2(0.0, 3.25), 2.9, stroke);
            let shoulders = (0..=16).map(|i| std::f32::consts::PI * (1.0 + i as f32 / 16.0)).map(|a| c + vec2(5.5 * a.cos(), 6.25 + 4.75 * a.sin()));
            p.add(Shape::closed_line(shoulders.collect(), stroke));
        }
    }
}

/// A place (or bookmark): its icon, name and label. `dim`: a
/// bookmark whose plugin isn't available. Returns whether the text was
/// shortened to fit.
#[allow(clippy::too_many_arguments)]
fn place_row(ui: &egui::Ui, theme: &Theme, rect: Rect, r: &Root, icon: PlaceIcon, lit: bool, focused: bool, dim: bool) -> bool {
    let p = ui.painter();
    if lit {
        theme.fill(p, rect, 6.0, theme.selection);
    }
    if focused {
        p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    let c = pos2(rect.left() + 18.0, rect.center().y);
    place_icon(p, c, theme, icon);
    let name_x = rect.left() + 34.0;
    let right = rect.right() - 10.0;
    let label_room = if r.label.as_ref().is_some_and(|label| !label.is_empty()) {
        let ellipsis = ui.fonts_mut(|f| f.layout_no_wrap("…".to_owned(), FontId::proportional(FONT), theme.muted));
        10.0 + ellipsis.size().x
    } else {
        0.0
    };
    let name_right = (right - label_room).max(name_x);
    let name_color = if dim { theme.muted } else { theme.text };
    let name = crate::panel::elide_end(ui, &r.name, FontId::proportional(FONT), name_color, name_right - name_x);
    let mut elided = name.elided;
    let label_x = name_x + name.size().x + 10.0;
    let name_clip = Rect::from_min_max(pos2(name_x, rect.top()), pos2(name_right, rect.bottom()));
    p.with_clip_rect(name_clip).galley(pos2(name_x, rect.center().y - name.size().y / 2.0), name, name_color);
    if let Some(label) = &r.label {
        if label_x < right {
            let g = crate::panel::elide_end(ui, label, FontId::proportional(FONT), theme.muted, right - label_x);
            elided |= g.elided;
            let label_clip = Rect::from_min_max(pos2(label_x, rect.top()), pos2(right, rect.bottom()));
            p.with_clip_rect(label_clip).galley(pos2(label_x, rect.center().y - g.size().y / 2.0), g, theme.muted);
        } else {
            elided |= !label.is_empty();
        }
    }
    elided
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_text_fits_and_reports_truncation() {
        let ctx = Context::default();
        let theme = Theme::light();
        for (name, label, expected_name, expected_label) in [
            ("C:", "System", false, false),
            ("C:", "A very long volume label that will not fit in the available space at all", false, true),
            ("a-very-long-bucket-name-that-continues-past-the-edge-of-the-menu-and-keeps-going", "Region", true, true),
        ] {
            let mut r = Root::new("/", name, root::DRIVE);
            r.label = Some(label.into());
            let mut truncated = false;
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(WIDTH - 12.0, ROW_H));
                truncated = place_row(ui, &theme, rect, &r, PlaceIcon::Drive, false, false, false);
            });
            let text: Vec<_> = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((text, shape.clip_rect)),
                _ => None,
            }).collect();
            assert_eq!(text.len(), 2);
            for ((text, clip), expected) in text.iter().zip([expected_name, expected_label]) {
                assert_eq!(text.galley.elided, expected, "{}", text.galley.job.text);
                assert!(text.pos.x + text.galley.size().x <= clip.right() + 1.0, "text must fit its allocated area");
                if expected {
                    assert_eq!(text.galley.rows.last().unwrap().glyphs.last().unwrap().chr, '…');
                }
            }
            assert_eq!(truncated, expected_name || expected_label);
            output.drop_without_applying_deltas();
        }
    }

    /// A menu of a local plugin, SFTP (no item icon), S3 and SQL Server.
    fn menu_of_kinds() -> DriveMenu {
        let info = |json: &str| match xcmd_protocol::Response::from_line(json) {
            Ok(xcmd_protocol::Response::Hello { info, .. }) => info,
            _ => panic!("not a hello: {json}"),
        };
        let mut m = DriveMenu::default();
        for (plugin, name, extra, places) in [
            (0, "Drives", r#""local":true"#, vec![
                Root::new("C:\\", "C:\\", root::DRIVE), Root::new("E:\\", "E:\\", root::REMOVABLE), Root::new("Z:\\", "Z:\\", root::NETWORK),
                Root::new("D:\\", "D:\\", root::OPTICAL), Root::new("C:\\Users\\me", "Home", root::HOME), Root::new("C:\\src", "src", root::FOLDER),
            ]),
            (1, "SFTP", r#""root_icon":"terminal""#, vec![Root::new("/web", "web", root::NETWORK)]),
            (2, "AWS S3", r#""root_icon":"bucket""#, vec![Root::new("/default", "default", root::PROFILE), Root::new("/x", "x", "something new")]),
            (3, "SQL Server", r#""root_icon":"database","root_item_icon":"server""#, vec![Root::new("/db", "db", root::NETWORK)]),
        ] {
            m.loading(plugin, name);
            m.set_icons(plugin, &info(&format!(r#"{{"id":0,"type":"hello","name":"{name}","protocol":1,"sep":"/","home":"/","columns":[{{"key":"name","label":"Name","type":"name"}}],{extra}}}"#)));
            m.set(plugin, name.into(), Some(String::new()), places);
            m.finished(plugin);
        }
        m
    }

    #[test]
    fn places_are_drawn_as_what_they_are() {
        use PlaceIcon::*;
        let m = menu_of_kinds();
        let icons: Vec<Vec<_>> = m.groups.iter().map(|g| g.places.iter().map(|r| g.place_icon(r)).collect()).collect();
        assert_eq!(icons, [
            vec![Drive, Removable, Network, Optical, Home, Folder],
            vec![Server],
            vec![Profile, RemoteFolder],
            vec![Object(ObjectIcon::Server)],
        ]);
    }

    #[test]
    fn a_panel_gets_the_icons_of_its_plugins_places() {
        let m = menu_of_kinds();
        assert_eq!(m.place_icons(1), [("/web".to_owned(), "web".to_owned(), PlaceIcon::Server)]);
        assert_eq!(m.place_icons(0)[1].2, PlaceIcon::Removable);
        assert!(m.place_icons(9).is_empty());
    }

    #[test]
    fn a_bookmark_of_a_place_is_drawn_as_that_place() {
        let m = menu_of_kinds();
        let icon = |plugin, path: &str| m.bookmark_icon(&BookmarkRow { name: "b".into(), plugin, path: path.into(), label: String::new(), unavailable: None });
        assert_eq!(icon(Some(0), "c:\\"), PlaceIcon::Drive);
        assert_eq!(icon(Some(0), "C:\\Windows"), PlaceIcon::Folder);
        assert_eq!(icon(Some(1), "/web/"), PlaceIcon::Server);
        assert_eq!(icon(Some(1), "/web/srv"), PlaceIcon::RemoteFolder);
        assert_eq!(icon(Some(0), "Z:\\docs"), PlaceIcon::RemoteFolder, "on a network drive");
        assert_eq!(icon(Some(0), r"\\nas\share\docs"), PlaceIcon::RemoteFolder);
        assert_eq!(icon(Some(2), ""), PlaceIcon::Top(crate::tabs::RootIcon::Bucket));
        assert_eq!(icon(None, "/web"), PlaceIcon::Folder, "its plugin isn't available");
    }

    #[test]
    fn place_icons_are_visibly_distinct() {
        use PlaceIcon::*;
        let theme = Theme::light();
        let ctx = Context::default();
        let mut drawn: Vec<Vec<egui::Shape>> = Vec::new();
        for icon in [Folder, RemoteFolder, Grouping, File, Archive, Drive, Removable, Network, Optical, Home, Server, Profile, Object(ObjectIcon::Server), Top(crate::tabs::RootIcon::Computer), Top(crate::tabs::RootIcon::Globe),
            Top(crate::tabs::RootIcon::Phone), Object(ObjectIcon::Phone), Top(crate::tabs::RootIcon::Cloud), Object(ObjectIcon::User)] {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| place_icon(ui.painter(), pos2(100.0, 100.0), &theme, icon));
            let shapes: Vec<_> = output.shapes.iter().map(|s| s.shape.clone()).collect();
            output.drop_without_applying_deltas();
            let bounds = shapes.iter().fold(Rect::NOTHING, |r, s| r.union(s.visual_bounding_rect()));
            assert!(Rect::from_center_size(pos2(100.0, 100.0), vec2(17.0, 17.0)).contains_rect(bounds), "{icon:?}: {bounds:?}");
            assert!(!drawn.contains(&shapes), "{icon:?} looks like another");
            drawn.push(shapes);
        }
    }

    #[test]
    fn truncated_location_shows_full_name_and_label_on_hover() {
        let ctx = Context::default();
        let theme = Theme::light();
        let name = "a-bucket-with-a-very-long-name-that-needs-to-be-shortened-to-fit-in-the-menu";
        let label = "A long region label";
        let mut place = Root::new("/bucket", name, root::NETWORK);
        place.label = Some(label.into());
        let mut menu = DriveMenu::default();
        menu.loading(1, "S3");
        menu.set(1, "Buckets".into(), None, vec![place]);
        menu.finished(1);
        menu.open(0, Rect::from_min_size(pos2(300.0, 10.0), vec2(20.0, 20.0)), (1, "/bucket".into()), false, false, false);
        let input = |time, events| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let warmup = ctx.run_ui(input(0.0, vec![]), |ui| { menu.show(ui.ctx(), &theme); });
        warmup.drop_without_applying_deltas();
        let first = ctx.run_ui(input(0.1, vec![]), |ui| { menu.show(ui.ctx(), &theme); });
        let position = first.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.job.text == name => {
                Some(pos2(text.pos.x + 5.0, text.pos.y + text.galley.size().y / 2.0))
            }
            _ => None,
        });
        first.drop_without_applying_deltas();
        let position = position.expect("location text was drawn");
        let hovered = ctx.run_ui(input(1.0, vec![egui::Event::PointerMoved(position)]), |ui| { menu.show(ui.ctx(), &theme); });
        hovered.drop_without_applying_deltas();
        let settle = ctx.run_ui(input(2.0, vec![]), |ui| { menu.show(ui.ctx(), &theme); });
        settle.drop_without_applying_deltas();
        let output = ctx.run_ui(input(3.0, vec![]), |ui| { menu.show(ui.ctx(), &theme); });
        let full = format!("{name}, {label}");
        let texts: Vec<_> = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
            _ => None,
        }).collect();
        output.drop_without_applying_deltas();
        assert!(texts.contains(&full), "tooltip must contain the complete name and label: {texts:?}");
    }

    fn menu(places: &[(&str, &str)], current: &str) -> DriveMenu {
        let mut m = DriveMenu::default();
        m.loading(0, "Local files");
        m.set(0, "Drives".into(), None, places.iter().map(|(p, n)| Root::new(*p, *n, root::DRIVE)).collect());
        m.open(0, Rect::NOTHING, (0, current.into()), false, true, false);
        m
    }

    fn lit_path(m: &DriveMenu) -> Option<String> {
        m.destination(m.open.as_ref()?.lit?).map(|(_, path)| path.to_owned())
    }

    #[test]
    fn lights_the_place_the_panel_is_in() {
        let m = menu(&[("C:\\", "C:"), ("D:\\", "D:")], "d:\\Photos\\2026");
        assert_eq!(lit_path(&m).as_deref(), Some("D:\\"));
        let m = menu(&[("/", "/"), ("/home/me", "Home"), ("/home/me2", "Other")], "/home/me/src");
        assert_eq!(lit_path(&m).as_deref(), Some("/home/me"), "the longest that contains it");
        let m = menu(&[("/", "/"), ("/home/me", "Home")], "/home/me2");
        assert_eq!(lit_path(&m).as_deref(), Some("/"), "/home/me2 is not inside /home/me");
        let m = menu(&[("C:\\", "C:")], "");
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(0)), "else its node");
    }

    #[test]
    fn keys_move_and_letters_choose() {
        let mut m = menu(&[("C:\\", "C:"), ("D:\\", "D:"), ("E:\\", "E:")], "C:\\");
        m.step(1);
        assert_eq!(lit_path(&m).as_deref(), Some("D:\\"));
        // [Drives, C:, D:, E:, Bookmarks]: from D:, 4 up wraps round to E:.
        m.step(-4);
        assert_eq!(lit_path(&m).as_deref(), Some("E:\\"), "wraps round, past the node and Bookmarks");
        m.step(isize::MIN);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(0)), "the first row is the node");
        let at = m.letter('e').unwrap();
        match m.go(at, false) {
            Some(DriveAction::Go { side: 0, plugin: 0, path, new_tab: false }) => assert_eq!(path, "E:\\"),
            _ => panic!(),
        }
        assert!(!m.is_open(), "choosing closes it");

        let mut m = menu(&[("/", "/"), ("/media/me/Music", "Music"), ("/mnt/media", "media")], "/");
        assert!(m.letter('m').is_none(), "two start with m: the next is lit");
        assert_eq!(lit_path(&m).as_deref(), Some("/media/me/Music"));
        assert!(m.letter('M').is_none());
        assert_eq!(lit_path(&m).as_deref(), Some("/mnt/media"));
        assert!(m.letter('x').is_none());
    }

    #[test]
    fn groups_by_plugin_and_keeps_places_between_openings() {
        let mut m = menu(&[("C:\\", "C:")], "C:\\");
        m.loading(1, "FTP");
        m.set(1, String::new(), None, vec![Root::new("ftp://example.org/", "example.org", root::NETWORK)]);
        assert_eq!(m.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["Drives", "FTP"], "no heading given: the plugin's name");
        m.step(1);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(1)), "↓ goes on to the next node, collapsed");
        m.right();
        m.step(1);
        assert_eq!(lit_path(&m).as_deref(), Some("ftp://example.org/"), "→ expands it, ↓ goes into it");
        m.failed(1, "offline".into());
        m.close();
        m.loading(0, "Local files");
        m.open(1, Rect::NOTHING, (0, "C:\\".into()), false, false, false);
        assert_eq!(lit_path(&m).as_deref(), Some("C:\\"), "shown at once, before the plugin answers again");
        assert_eq!(m.side(), Some(1));
    }

    #[test]
    fn keeps_the_selected_plugin_when_places_share_a_path() {
        let mut m = menu(&[("/", "Local")], "/");
        m.loading(1, "S3");
        m.set(1, "Buckets".into(), None, vec![Root::new("/", "S3 root", root::NETWORK)]);
        m.toggle(Node::Plugin(1));
        m.step(2);
        m.set(0, "Drives".into(), None, vec![Root::new("/", "Local", root::DRIVE)]);
        assert!(matches!(m.go(m.open.as_ref().unwrap().lit.unwrap(), false),
            Some(DriveAction::Go { plugin: 1, path, .. }) if path == "/"));
    }

    #[test]
    fn empty_group_heading_is_selectable_and_stays_selected_after_refresh() {
        let mut m = menu(&[("C:\\", "C:")], "C:\\");
        m.loading(3, "SFTP");
        m.set(3, "SFTP".into(), Some("/".into()), vec![]);
        m.finished(3);
        m.open(1, Rect::NOTHING, (3, "/".into()), false, true, false);
        assert_eq!(lit_path(&m).as_deref(), Some("/"));
        let at = m.letter('s').unwrap();
        m.set(3, "SFTP".into(), Some("/".into()), vec![Root::new("/saved", "Saved", root::NETWORK)]);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(1)));
        assert!(matches!(m.go(at, true),
            Some(DriveAction::Go { side: 1, plugin: 3, path, new_tab: true }) if path == "/"));
    }

    #[test]
    fn keyboard_moves_through_headings_and_places() {
        let mut m = menu(&[("C:\\", "C:")], "C:\\");
        m.set(0, "Drives".into(), Some(String::new()), vec![Root::new("C:\\", "C:", root::DRIVE)]);
        m.loading(1, "S3");
        m.set(1, "AWS S3".into(), Some("/".into()), vec![Root::new("/work", "Work", root::NETWORK)]);
        m.step(-1);
        assert_eq!(lit_path(&m).as_deref(), Some(""));
        m.step(1);
        assert_eq!(lit_path(&m).as_deref(), Some("C:\\"));
        m.step(1);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(1)));
        m.set(0, "Drives".into(), Some(String::new()), vec![Root::new("C:\\", "C:", root::DRIVE)]);
        assert!(matches!(m.go(m.open.as_ref().unwrap().lit.unwrap(), false),
            Some(DriveAction::Go { plugin: 1, path, .. }) if path == "/"));
    }

    #[test]
    fn clicking_empty_group_heading_opens_its_root() {
        let ctx = Context::default();
        let theme = Theme::light();
        let mut m = DriveMenu::default();
        m.loading(3, "SFTP");
        m.set(3, "SFTP".into(), Some("/".into()), vec![]);
        m.finished(3);
        m.open(0, Rect::from_min_size(pos2(300.0, 20.0), vec2(30.0, 30.0)), (0, String::new()), false, false, false);
        let mut pointer = pos2(0.0, 0.0);
        let mut actions = Vec::new();
        for frame in 0..5 {
            let events = if frame < 2 {
                vec![]
            } else if frame == 2 {
                vec![egui::Event::PointerMoved(pointer)]
            } else {
                vec![egui::Event::PointerButton { pos: pointer, button: egui::PointerButton::Primary, pressed: frame == 3, modifiers: Default::default() }]
            };
            let output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                events, ..Default::default()
            }, |ui| { actions.extend(m.show(ui.ctx(), &theme)); });
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    if text.galley.text() == "SFTP" { pointer = text.pos + text.galley.size() / 2.0; }
                }
            }
            output.drop_without_applying_deltas();
        }
        assert!(actions.iter().any(|action| matches!(action,
            DriveAction::Go { side: 0, plugin: 3, path, new_tab: false } if path == "/")));
    }

    #[test]
    fn menu_grows_when_more_places_arrive_and_the_window_gets_taller() {
        let ctx = Context::default();
        let theme = Theme::dark();
        let mut m = DriveMenu::default();
        m.loading(0, "Local");
        m.set(0, "Drives".into(), Some(String::new()), vec![Root::new("/drive0", "Drive 0", root::DRIVE)]);
        m.loading(3, "SFTP");
        m.set(3, "SFTP".into(), Some("/".into()), vec![]);
        m.open(0, Rect::from_min_size(pos2(300.0, 20.0), vec2(30.0, 30.0)), (0, "/drive0".into()), false, true, false);
        for (stage, height) in [800.0, 800.0, 400.0, 800.0].into_iter().enumerate() {
            if stage == 1 {
                m.set(0, "Drives".into(), Some(String::new()),
                    (0..18).map(|i| Root::new(format!("/drive{i}"), format!("Drive {i}"), root::DRIVE)).collect());
            }
            let mut first_visible = false;
            let mut heading_visible = false;
            for frame in 0..4 {
                let output = ctx.run_ui(egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, height))),
                    time: Some((stage * 4 + frame) as f64),
                    ..Default::default()
                }, |ui| { m.show(ui.ctx(), &theme); });
                first_visible = false;
                heading_visible = false;
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        let visible = shape.clip_rect.contains(text.pos + text.galley.size() / 2.0)
                            && text.pos.y < height;
                        if text.galley.text() == "Drive 0" { first_visible = visible; }
                        if text.galley.text() == "SFTP" { heading_visible = visible; }
                    }
                }
                output.drop_without_applying_deltas();
            }
            assert!(first_visible);
            assert_eq!(heading_visible, height == 800.0, "stage {stage}: scroll only when the list exceeds the available height");
        }
    }

    #[test]
    fn keyboard_reveals_a_heading_below_a_long_list() {
        let ctx = Context::default();
        let theme = Theme::dark();
        let mut m = DriveMenu::default();
        m.loading(0, "Local");
        m.set(0, "Drives".into(), Some(String::new()),
            (0..30).map(|i| Root::new(format!("/drive{i}"), format!("Drive {i}"), root::DRIVE)).collect());
        m.loading(3, "SFTP");
        m.set(3, "SFTP".into(), Some("/".into()), vec![]);
        m.open(0, Rect::from_min_size(pos2(300.0, 20.0), vec2(30.0, 30.0)), (0, "/drive0".into()), false, true, false);
        let mut visible = false;
        for frame in 0..6 {
            let events = if frame == 2 {
                vec![egui::Event::Key { key: Key::End, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }]
            } else { vec![] };
            let output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 400.0))),
                time: Some(frame as f64),
                events, ..Default::default()
            }, |ui| { m.show(ui.ctx(), &theme); });
            visible = output.shapes.iter().any(|shape| match &shape.shape {
                egui::Shape::Text(text) => text.galley.text() == "Bookmarks"
                    && shape.clip_rect.contains(text.pos + text.galley.size() / 2.0)
                    && text.pos.y < 400.0,
                _ => false,
            });
            output.drop_without_applying_deltas();
        }
        // The last row: the Bookmarks node (always there, after SFTP).
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::BookmarksHeading));
        assert!(visible, "Keyboard navigation must reveal the selected heading");
    }

    fn with_bookmarks(m: &mut DriveMenu, rows: &[(&str, Option<&str>)], _can_bookmark: bool, bookmarked: Option<usize>) {
        let rows = rows
            .iter()
            .map(|(name, why)| BookmarkRow {
                name: (*name).into(),
                plugin: if why.is_some() { None } else { Some(0) },
                path: format!("/{name}"),
                label: format!("/{name}"),
                unavailable: why.map(String::from),
            })
            .collect();
        m.set_bookmarks(rows, bookmarked);
    }

    #[test]
    fn bookmarks_come_last_and_ctrl_d_lights_them() {
        let mut m = DriveMenu::default();
        m.loading(0, "Local files");
        m.set(0, "Drives".into(), None, vec![Root::new("C:\\", "C:", root::DRIVE)]);
        with_bookmarks(&mut m, &[("Projects", None), ("Web", None)], true, None);
        m.open(0, Rect::NOTHING, (0, "C:\\".into()), false, true, true);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Bookmark(0)));
        assert_eq!(m.all().collect::<Vec<_>>(), [Row::Heading(0), Row::BookmarksHeading, Row::Bookmark(0), Row::Bookmark(1), Row::Toggle],
            "bookmarks last; Ctrl+D: only Bookmarks expanded");
        // Places arriving don't move the light off a bookmark.
        m.set(0, "Drives".into(), None, vec![Root::new("C:\\", "C:", root::DRIVE), Root::new("D:\\", "D:", root::DRIVE)]);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Bookmark(0)));
        // Opened without Ctrl+D: the panel's place, as before.
        m.open(0, Rect::NOTHING, (0, "C:\\".into()), false, true, false);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Place(0, 0)));
    }

    #[test]
    fn choosing_bookmarks_and_the_toggle_row() {
        let mut m = DriveMenu::default();
        with_bookmarks(&mut m, &[("Projects", None), ("Gone", Some("The ftp plugin isn't installed"))], true, None);
        m.open(1, Rect::NOTHING, (0, "/x".into()), false, true, true);
        match m.letter('p').and_then(|at| m.go(at, false)) {
            Some(DriveAction::Go { side: 1, plugin: 0, path, new_tab: false }) => assert_eq!(path, "/Projects"),
            _ => panic!("the bookmark opens"),
        }
        m.open(1, Rect::NOTHING, (0, "/x".into()), false, true, true);
        assert!(matches!(m.go(Row::Bookmark(1), false), Some(DriveAction::Unavailable(why)) if why.contains("ftp")));
        assert!(m.is_open(), "it stays open on an unavailable one");
        assert!(matches!(m.go_to(Row::Bookmark(0), false, true), Some(DriveAction::Go { side: 0, .. })), "Shift+Enter: the other panel");
        m.open(1, Rect::NOTHING, (0, "/x".into()), false, true, true);
        assert!(matches!(m.go(Row::Toggle, false), Some(DriveAction::AddBookmark { side: 1 })));
        assert!(!m.is_open());
        m.open(1, Rect::NOTHING, (0, "/x".into()), false, true, true);
        assert!(matches!(m.go(Row::BookmarksHeading, false), Some(DriveAction::OpenBookmarks { side: 1, new_tab: false })),
            "the Bookmarks node opens the Bookmarks location");
        m.open(1, Rect::NOTHING, (0, "/x".into()), true, true, true);
        assert!(matches!(m.enter(Row::BookmarksHeading, false), Some(DriveAction::OpenBookmarks { side: 1, new_tab: true })),
            "from ▾: in a new tab");
    }

    #[test]
    fn removed_bookmarks_keep_the_light_and_add_bookmark_is_always_there() {
        let mut m = DriveMenu::default();
        with_bookmarks(&mut m, &[("A", None), ("B", None), ("C", None)], false, Some(1));
        m.open(0, Rect::NOTHING, (0, "/B".into()), false, true, true);
        m.step(1);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Bookmark(1)));
        // Removed (in the Bookmarks location): the light stays at that place, or the last.
        with_bookmarks(&mut m, &[("A", None), ("C", None)], false, None);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Bookmark(1)));
        with_bookmarks(&mut m, &[("A", None)], false, None);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Bookmark(0)));
        with_bookmarks(&mut m, &[], false, None);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Toggle), "none left: Add bookmark…");
        assert_eq!(m.all().collect::<Vec<_>>(), [Row::BookmarksHeading, Row::Toggle]);
    }

    #[test]
    fn from_the_tab_strip_a_place_opens_in_a_new_tab() {
        let mut m = menu(&[("C:\\", "C:"), ("E:\\", "E:")], "C:\\");
        assert_eq!(m.opened(), Some((0, false)), "Alt+F1 and the path's icon: the current tab");
        m.close();
        m.open(0, Rect::NOTHING, (0, "C:\\".into()), true, true, false);
        assert_eq!(m.opened(), Some((0, true)), "▾: new tabs");
        let at = m.letter('e').unwrap();
        assert!(matches!(m.go(at, false), Some(DriveAction::Go { new_tab: true, .. })), "a letter too");
        m.open(0, Rect::NOTHING, (0, "C:\\".into()), true, true, false);
        let at = m.open.as_ref().unwrap().lit.unwrap();
        assert!(matches!(m.go(at, true), Some(DriveAction::Go { new_tab: false, .. })), "Ctrl: the current tab");
        m.open(0, Rect::NOTHING, (0, "C:\\".into()), false, true, false);
        let at = m.open.as_ref().unwrap().lit.unwrap();
        assert!(matches!(m.go(at, true), Some(DriveAction::Go { new_tab: true, .. })), "Ctrl from the icon: a new tab");
    }

    /// Drives (current), S3 with two places, SFTP with none, and bookmarks.
    fn tree() -> DriveMenu {
        let mut m = DriveMenu::default();
        m.loading(0, "Local files");
        m.set(0, "Drives".into(), Some(String::new()), vec![Root::new("C:\\", "C:", root::DRIVE), Root::new("D:\\", "D:", root::DRIVE)]);
        m.loading(1, "S3");
        m.set(1, "AWS S3".into(), Some("/".into()), vec![Root::new("/work", "Work", root::NETWORK), Root::new("/home", "Home", root::NETWORK)]);
        m.loading(3, "SFTP");
        m.set(3, "SFTP".into(), Some("/".into()), vec![]);
        with_bookmarks(&mut m, &[("Projects", None)], false, None);
        m.open(0, Rect::NOTHING, (0, "D:\\Photos".into()), false, true, false);
        m
    }

    #[test]
    fn only_the_current_node_starts_expanded() {
        let m = tree();
        assert_eq!(
            m.all().collect::<Vec<_>>(),
            [Row::Heading(0), Row::Place(0, 0), Row::Place(0, 1), Row::Heading(1), Row::Heading(2), Row::BookmarksHeading]
        );
        assert_eq!(lit_path(&m).as_deref(), Some("D:\\"));
        assert!(!m.has_children(Node::Plugin(3)), "an empty plugin has nothing to expand, and no \"Nothing here\"");
    }

    #[test]
    fn arrows_expand_collapse_and_move_between_nodes_and_rows() {
        let mut m = tree();
        m.left();
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(0)), "← from a place: its node");
        m.left();
        assert_eq!(m.all().collect::<Vec<_>>(), [Row::Heading(0), Row::Heading(1), Row::Heading(2), Row::BookmarksHeading], "← on a node: collapsed");
        m.step(1);
        m.right();
        assert!(m.is_expanded(Node::Plugin(1)), "→ on a node: expanded");
        m.right();
        assert_eq!(lit_path(&m).as_deref(), Some("/work"), "→ again: its first row");
        m.toggle(Node::Plugin(1));
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(1)), "collapsing moves the light to the node");
        m.step(isize::MAX);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::BookmarksHeading));
        m.right();
        assert!(m.is_open() && m.is_expanded(Node::Bookmarks), "→ on Bookmarks expands it");
        assert!(matches!(m.enter(Row::Heading(2), false), Some(DriveAction::Go { plugin: 3, .. })), "Enter on a plugin with a root opens it");
    }

    #[test]
    fn a_letter_finds_places_in_collapsed_nodes() {
        let mut m = tree();
        assert!(matches!(m.letter('w').and_then(|at| m.go(at, false)), Some(DriveAction::Go { plugin: 1, path, .. }) if path == "/work"));
        let mut m = tree();
        m.toggle(Node::Plugin(0));
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(0)));
        assert!(m.letter('d').is_none(), "Drives and D: start with d: the next is lit");
        assert_eq!(lit_path(&m).as_deref(), Some("D:\\"));
        assert!(m.is_expanded(Node::Plugin(0)), "its node opens to show it");
    }

    #[test]
    fn clicking_a_chevron_expands_without_choosing() {
        let ctx = Context::default();
        let theme = Theme::light();
        let mut m = tree();
        let mut chevron = None;
        let mut actions = Vec::new();
        for frame in 0..6 {
            let events = match (frame, chevron) {
                (3, Some(p)) => vec![egui::Event::PointerMoved(p)],
                (4 | 5, Some(p)) => vec![egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: frame == 4, modifiers: Default::default() }],
                _ => vec![],
            };
            let output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                events, ..Default::default()
            }, |ui| { actions.extend(m.show(ui.ctx(), &theme)); });
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    if text.galley.text() == "AWS S3" && chevron.is_none() {
                        chevron = Some(pos2(text.pos.x - 33.0, text.pos.y + text.galley.size().y / 2.0));
                    }
                    assert_ne!(text.galley.text(), "Nothing here");
                }
            }
            output.drop_without_applying_deltas();
        }
        assert!(!actions.iter().any(|a| matches!(a, DriveAction::Go { .. })), "the chevron doesn't open the root");
        assert!(m.is_open() && m.is_expanded(Node::Plugin(1)));
    }

    #[test]
    fn the_current_place_is_lit_when_it_arrives_after_opening() {
        let mut m = DriveMenu::default();
        with_bookmarks(&mut m, &[("Projects", None)], true, None);
        // The first opening: nothing listed yet.
        m.open(0, Rect::NOTHING, (3, "/server/home/me".into()), false, false, false);
        m.loading(0, "Local files");
        m.loading(3, "SFTP");
        m.set(0, "Drives".into(), Some(String::new()), vec![Root::new("C:\\", "C:", root::DRIVE)]);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(1)), "SFTP not listed yet: its node");
        m.set(3, "SFTP".into(), Some(String::new()), vec![Root::new("/alpha", "alpha", root::NETWORK), Root::new("/server", "server", root::NETWORK)]);
        assert_eq!(lit_path(&m).as_deref(), Some("/server"), "then its place, not the node or the first");
        m.step(-1);
        m.set(3, "SFTP".into(), Some(String::new()), vec![Root::new("/alpha", "alpha", root::NETWORK), Root::new("/server", "server", root::NETWORK)]);
        assert_eq!(lit_path(&m).as_deref(), Some("/alpha"), "moved by the keys: it stays");
    }

    #[test]
    fn in_the_bookmarks_location_its_node_is_expanded_and_lit() {
        let mut m = tree();
        m.open(0, Rect::NOTHING, (4, String::new()), false, true, false);
        m.in_bookmarks();
        assert!(m.is_expanded(Node::Bookmarks) && !m.is_expanded(Node::Plugin(0)));
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::BookmarksHeading));
        m.set(1, "AWS S3".into(), Some("/".into()), vec![Root::new("/work", "Work", root::NETWORK)]);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::BookmarksHeading), "places arriving keep it lit");
    }

    #[test]
    fn a_plugins_actions_come_after_its_places_and_are_chosen_with_their_tab() {
        let mut m = DriveMenu::default();
        m.loading(3, "SFTP");
        m.set(3, "SFTP".into(), Some(String::new()), vec![]);
        m.set_actions(3, vec![RootAction::new("new-connection", "New connection…")]);
        m.open(1, Rect::NOTHING, (3, String::new()), false, true, false);
        assert!(m.has_children(Node::Plugin(3)), "an action is something to expand to, with no places");
        assert_eq!(m.all().collect::<Vec<_>>(), [Row::Heading(0), Row::Action(0, 0), Row::BookmarksHeading]);
        assert!(matches!(m.go(Row::Action(0, 0), false),
            Some(DriveAction::PluginAction { side: 1, plugin: 3, action, new_tab: false }) if action == "new-connection"));
        assert!(!m.is_open());
        m.open(1, Rect::NOTHING, (3, String::new()), true, true, false);
        assert!(matches!(m.go(Row::Action(0, 0), false), Some(DriveAction::PluginAction { new_tab: true, .. })), "from ▾: a new tab");
        // Gone in a later answer: the light goes to the node.
        m.open(1, Rect::NOTHING, (3, String::new()), false, true, false);
        m.step(1);
        m.set_actions(3, vec![]);
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(0)));
    }
}

