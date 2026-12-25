use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton};
use xcmd_core::host::{HostEvent, PluginHost, Waker};
use xcmd_core::listing::{Columns, Listing, Sort};
use xcmd_core::path;
use xcmd_protocol::{ask, Choice, FormField, FormSection, Request, Response, Root};

#[path = "operations.rs"]
mod operations;
#[path = "properties.rs"]
mod properties;
use operations::{FileAction, FormTarget, Operation};

pub struct Panel {
    pub plugin: usize,
    pub listing: Listing,
    pub cursor: usize,
    pub request: Option<u64>,
    pub page: usize,
    pub offset: usize,
    pub manual_scroll: bool,
    pending_select: Option<String>,
    pub tabs: Vec<TabState>,
    pub active_tab: usize,
    pub tab_offset: usize,
    pub reveal_tab: bool,
    pub marked: HashSet<String>,
}

#[derive(Clone)]
pub struct TabState {
    pub plugin: usize,
    pub path: String,
    selected: Option<String>,
    back: Vec<TabLocation>,
    forward: Vec<TabLocation>,
}

#[derive(Clone)]
struct TabLocation {
    plugin: usize,
    path: String,
    selected: Option<String>,
}

#[derive(Clone, Copy)]
pub struct PaletteCommand {
    pub title: &'static str,
    action: PaletteAction,
}

#[derive(Clone, Copy)]
enum PaletteAction {
    Open,
    GoUp,
    GoHome,
    Back,
    Forward,
    Refresh,
    SwitchPanel,
    Places,
    NewTab,
    OpenInNewTab,
    CloseTab,
    ReopenTab,
    NextTab,
    PreviousTab,
    SwapPanels,
    File(FileAction),
    Properties,
    SelectAll,
    Quit,
}

pub const PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        title: "Copy selected items",
        action: PaletteAction::File(FileAction::Copy),
    },
    PaletteCommand {
        title: "Move selected items",
        action: PaletteAction::File(FileAction::Move),
    },
    PaletteCommand {
        title: "Rename current item",
        action: PaletteAction::File(FileAction::Rename),
    },
    PaletteCommand {
        title: "Create folder",
        action: PaletteAction::File(FileAction::Mkdir),
    },
    PaletteCommand {
        title: "Delete selected items",
        action: PaletteAction::File(FileAction::Delete { permanent: false }),
    },
    PaletteCommand {
        title: "Properties of selected items",
        action: PaletteAction::Properties,
    },
    PaletteCommand {
        title: "Select all items",
        action: PaletteAction::SelectAll,
    },
    PaletteCommand {
        title: "Open selected folder",
        action: PaletteAction::Open,
    },
    PaletteCommand {
        title: "Go to parent folder",
        action: PaletteAction::GoUp,
    },
    PaletteCommand {
        title: "Go to home folder",
        action: PaletteAction::GoHome,
    },
    PaletteCommand {
        title: "Back to previous folder",
        action: PaletteAction::Back,
    },
    PaletteCommand {
        title: "Forward to next folder",
        action: PaletteAction::Forward,
    },
    PaletteCommand {
        title: "Refresh folder",
        action: PaletteAction::Refresh,
    },
    PaletteCommand {
        title: "Switch panel",
        action: PaletteAction::SwitchPanel,
    },
    PaletteCommand {
        title: "Open places",
        action: PaletteAction::Places,
    },
    PaletteCommand {
        title: "New tab",
        action: PaletteAction::NewTab,
    },
    PaletteCommand {
        title: "Open folder in new tab",
        action: PaletteAction::OpenInNewTab,
    },
    PaletteCommand {
        title: "Close tab",
        action: PaletteAction::CloseTab,
    },
    PaletteCommand {
        title: "Reopen closed tab",
        action: PaletteAction::ReopenTab,
    },
    PaletteCommand {
        title: "Next tab",
        action: PaletteAction::NextTab,
    },
    PaletteCommand {
        title: "Previous tab",
        action: PaletteAction::PreviousTab,
    },
    PaletteCommand {
        title: "Swap panels",
        action: PaletteAction::SwapPanels,
    },
    PaletteCommand {
        title: "Quit",
        action: PaletteAction::Quit,
    },
];

#[derive(Default)]
pub struct Palette {
    pub query: String,
    pub cursor: usize,
}

impl Palette {
    pub fn matches(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        let mut matches: Vec<_> = PALETTE_COMMANDS
            .iter()
            .enumerate()
            .filter_map(|(index, command)| {
                let chars: Vec<_> = command.title.to_lowercase().chars().collect();
                let mut score = 0;
                let mut offset = 0;
                let mut previous = None::<usize>;
                for needle in query.chars() {
                    let position = chars
                        .iter()
                        .enumerate()
                        .skip(offset)
                        .find(|(_, c)| **c == needle)?
                        .0;
                    if previous.is_some_and(|p| p + 1 == position) {
                        score += 1;
                    }
                    previous = Some(position);
                    offset = position + 1;
                }
                Some((index, score))
            })
            .collect();
        matches.sort_by_key(|(index, score)| {
            (
                std::cmp::Reverse(*score),
                PALETTE_COMMANDS[*index].title.len(),
            )
        });
        matches.into_iter().map(|(index, _)| index).collect()
    }
}

impl Panel {
    fn new(plugin: usize, host: &PluginHost) -> Self {
        Self {
            plugin,
            listing: Listing::new(
                host.info.home.clone(),
                None,
                Sort::default(),
                false,
                Arc::new(Columns::new(host.info.columns.clone())),
            ),
            cursor: 0,
            request: None,
            page: 1,
            offset: 0,
            manual_scroll: false,
            pending_select: None,
            tabs: vec![TabState {
                plugin,
                path: host.info.home.clone(),
                selected: None,
                back: Vec::new(),
                forward: Vec::new(),
            }],
            active_tab: 0,
            tab_offset: 0,
            reveal_tab: true,
            marked: HashSet::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.listing.len() + usize::from(self.listing.parent.is_some())
    }

    fn selected_name(&self) -> Option<&str> {
        let index = self
            .cursor
            .checked_sub(usize::from(self.listing.parent.is_some()))?;
        self.listing.get(index).map(|row| row.entry.name.as_str())
    }

    fn refresh_view(&mut self) {
        let name = self.selected_name().map(str::to_owned);
        self.listing.refresh_view();
        let wanted = self.pending_select.as_deref().or(name.as_deref());
        if let Some(position) = wanted.and_then(|name| self.listing.position_of(name)) {
            self.cursor = position + usize::from(self.listing.parent.is_some());
            self.pending_select = None;
        } else {
            self.cursor = self.cursor.min(self.len().saturating_sub(1));
        }
        self.sync_tab();
    }

    fn location(&self) -> TabLocation {
        TabLocation {
            plugin: self.plugin,
            path: self.listing.path.clone(),
            selected: self.selected_name().map(str::to_owned),
        }
    }

    fn sync_tab(&mut self) {
        let location = self.location();
        let tab = &mut self.tabs[self.active_tab];
        tab.plugin = location.plugin;
        tab.path = location.path;
        tab.selected = self.pending_select.clone().or(location.selected);
    }
}

#[derive(Clone)]
pub struct Place {
    pub plugin: usize,
    pub name: String,
    pub path: String,
}

pub struct Places {
    pub side: usize,
    pub cursor: usize,
    generation: u64,
    groups: BTreeMap<usize, Vec<Place>>,
    moved: bool,
}

impl Places {
    pub fn entries(&self) -> Vec<&Place> {
        self.groups.values().flatten().collect()
    }

    fn replace(
        &mut self,
        plugin: usize,
        group: String,
        path: Option<String>,
        roots: Vec<Root>,
        current: &TabLocation,
    ) {
        let selected = self
            .entries()
            .get(self.cursor)
            .map(|p| (p.plugin, p.path.clone()));
        let mut places = Vec::new();
        if let Some(path) = path {
            places.push(Place {
                plugin,
                name: group,
                path,
            });
        }
        places.extend(roots.into_iter().map(|root| Place {
            plugin,
            name: format!(
                    "  {}{}",
                    root.name,
                    root.label
                        .map_or(String::new(), |label| format!("  {label}"))
                ),
            path: root.path,
        }));
        self.groups.insert(plugin, places);
        let entries = self.entries();
        let selected_index = selected.and_then(|(plugin, path)| {
            entries
                .iter()
                .position(|p| p.plugin == plugin && p.path == path)
        });
        let current_path = current.path.to_lowercase();
        let current_index = entries
            .iter()
            .enumerate()
            .filter(|(_, place)| place.plugin == current.plugin)
            .filter(|(_, place)| {
                let path = place.path.to_lowercase();
                !path.is_empty()
                    && (current_path == path
                        || (current_path.starts_with(&path)
                            && (path.ends_with(['/', '\\'])
                                || current_path[path.len()..].starts_with(['/', '\\']))))
            })
            .max_by_key(|(_, place)| place.path.len())
            .map(|(index, _)| index)
            .or_else(|| {
                entries
                    .iter()
                    .position(|p| p.plugin == current.plugin && p.path.is_empty())
            });
        self.cursor = if self.moved {
            selected_index.or(current_index)
        } else {
            current_index.or(selected_index)
        }
        .unwrap_or(0);
    }
}

pub struct Form {
    pub plugin: usize,
    pub id: u64,
    pub q: u64,
    pub title: String,
    pub message: String,
    /// Whose `open` is as the user left it.
    pub sections: Vec<FormSection>,
    pub fields: Vec<FormField>,
    pub choices: Vec<Choice>,
    /// Which of [`Form::rows`] has the keyboard.
    pub focus: usize,
    pub scroll: Option<u16>,
    pub error: Option<String>,
    target: FormTarget,
}

/// What the keyboard goes through in a [`Form`], by its place in the list
/// it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormRow {
    Field(usize),
    Section(usize),
    Choice(usize),
}

impl Form {
    /// The fields in no section, each section's line with its fields if it
    /// is open, and the choices.
    pub fn rows(&self) -> Vec<FormRow> {
        let within = |section: Option<&str>| -> Vec<FormRow> {
            (0..self.fields.len()).filter(|&i| self.fields[i].section.as_deref() == section).map(FormRow::Field).collect()
        };
        let mut rows = within(None);
        for (i, section) in self.sections.iter().enumerate() {
            rows.push(FormRow::Section(i));
            if section.open {
                rows.extend(within(Some(&section.key)));
            }
        }
        rows.extend((0..self.choices.len()).map(FormRow::Choice));
        rows
    }

    /// Fills in the next of field `i`'s suggestions after the one filled in
    /// now (the first, if none is), or the one before it.
    fn suggest(&mut self, i: usize, next: bool) {
        let suggestions = self.fields[i].suggestions.clone();
        let count = suggestions.len();
        if count == 0 {
            return;
        }
        let filled = |s: &xcmd_protocol::Suggestion| s.values.iter().all(|(k, v)| self.fields.iter().any(|f| f.key == *k && f.value == *v));
        let at = match (suggestions.iter().position(filled), next) {
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => (at + count - 1) % count,
            (None, true) => 0,
            (None, false) => count - 1,
        };
        suggestions[at].fill(&mut self.fields);
        self.error = None;
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(field) = self
            .fields
            .iter()
            .find(|field| field.required && field.value.is_empty())
        {
            return Err(format!("{} is required", field.label));
        }
        Ok(())
    }
}

fn wipe(value: &mut String) {
    unsafe {
        for byte in value.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    value.clear();
}

impl Drop for Form {
    fn drop(&mut self) {
        for field in &mut self.fields {
            if field.secret {
                wipe(&mut field.value);
            }
        }
    }
}

enum Pending {
    List(usize),
    Roots { generation: u64, plugin: usize },
    Operation,
    /// Values for a Properties form of items of `path`.
    Props { plugin: usize, path: String, sel: Box<xcmd_core::props::Selection> },
}

pub struct App {
    pub hosts: Vec<Arc<PluginHost>>,
    pub panels: [Panel; 2],
    pub active: usize,
    pub places: Option<Places>,
    pub forms: VecDeque<Form>,
    pub palette: Option<Palette>,
    pub message: String,
    pending: HashMap<u64, Pending>,
    places_generation: u64,
    closed_tabs: Vec<(usize, TabState)>,
    tab_drag: Option<(usize, usize)>,
    tab_drag_position: Option<(u16, u16)>,
    last_drag_scroll: Option<Instant>,
    last_panel_click: Option<(usize, usize, Instant)>,
    operation: Option<Operation>,
}

impl App {
    pub fn new() -> io::Result<Self> {
        let waker: Waker = Arc::new(|| {});
        // The plugins xcmd finds: Local files first, then the other file
        // systems (S3, SFTP…), as the desktop app finds them.
        let registry = xcmd_core::registry::Registry::discover(vec![xcmd_core::registry::local_package()]);
        let local = registry.entry("local.files").ok_or_else(|| io::Error::other("Local plugin not found"))?;
        let mut hosts = vec![PluginHost::spawn(local.launch.command()?, waker.clone())?];
        let mut errors = Vec::new();
        for entry in registry.serving(xcmd_protocol::manifest::role::FILESYSTEM).filter(|e| e.key != "local.files") {
            match entry.launch.command().and_then(|command| PluginHost::spawn(command, waker.clone())) {
                Ok(host) => hosts.push(host),
                Err(error) => errors.push(format!("Could not start {}: {error}", entry.key)),
            }
        }
        Self::with_hosts(hosts, errors.join("; "))
    }

    pub(crate) fn with_hosts(hosts: Vec<PluginHost>, message: String) -> io::Result<Self> {
        let local = hosts
            .first()
            .ok_or_else(|| io::Error::other("Local plugin not found"))?;
        let panels = [Panel::new(0, local), Panel::new(0, local)];
        let mut app = Self {
            hosts: hosts.into_iter().map(Arc::new).collect(),
            panels,
            active: 0,
            places: None,
            forms: VecDeque::new(),
            palette: None,
            message,
            pending: HashMap::new(),
            places_generation: 0,
            closed_tabs: Vec::new(),
            tab_drag: None,
            tab_drag_position: None,
            last_drag_scroll: None,
            last_panel_click: None,
            operation: None,
        };
        for side in 0..2 {
            let path = app.panels[side].listing.path.clone();
            app.navigate(side, 0, path)?;
        }
        Ok(app)
    }

    fn navigate(&mut self, side: usize, plugin: usize, path: String) -> io::Result<()> {
        self.navigate_to(side, plugin, path, None, true)
    }

    fn navigate_to(
        &mut self,
        side: usize,
        plugin: usize,
        path: String,
        selected: Option<String>,
        record_history: bool,
    ) -> io::Result<()> {
        let panel = &mut self.panels[side];
        if let Some(id) = panel.request.take() {
            self.hosts[panel.plugin].cancel(id);
            self.pending.remove(&id);
            self.forms.retain(|form| form.id != id);
            panel.listing.cancel();
        }
        let host = &self.hosts[plugin];
        let id = host.next_id();
        host.send(&Request::List {
            id,
            path: path.clone(),
            base: None,
        })?;
        if record_history && (panel.plugin != plugin || panel.listing.path != path) {
            let location = panel.location();
            let tab = &mut panel.tabs[panel.active_tab];
            tab.back.push(location);
            tab.forward.clear();
        }
        panel.plugin = plugin;
        panel.listing = Listing::new(
            path,
            None,
            Sort::default(),
            false,
            Arc::new(Columns::new(host.info.columns.clone())),
        );
        panel.cursor = 0;
        panel.offset = 0;
        panel.marked.clear();
        panel.manual_scroll = false;
        panel.pending_select = selected;
        panel.sync_tab();
        panel.reveal_tab = true;
        panel.request = Some(id);
        self.pending.insert(id, Pending::List(side));
        Ok(())
    }

    fn try_navigate(&mut self, side: usize, plugin: usize, path: String) {
        if let Err(error) = self.navigate(side, plugin, path) {
            self.message = format!("Could not open folder: {error}");
        }
    }

    fn go_up(&mut self) {
        let side = self.active;
        let panel = &self.panels[side];
        let sep = &self.hosts[panel.plugin].info.sep;
        let parent = panel
            .listing
            .parent
            .clone()
            .or_else(|| path::parent(&panel.listing.path, sep));
        if let Some(parent) = parent {
            let selected = path::file_name(&panel.listing.path, sep);
            if let Err(error) = self.navigate_to(side, panel.plugin, parent, Some(selected), true) {
                self.message = format!("Could not open folder: {error}");
            }
        }
    }

    fn go_history(&mut self, back: bool) {
        let side = self.active;
        let panel = &self.panels[side];
        let here = panel.location();
        let tab = &panel.tabs[panel.active_tab];
        let stack = if back { &tab.back } else { &tab.forward };
        let Some(index) = stack
            .iter()
            .rposition(|item| item.plugin != here.plugin || item.path != here.path)
        else {
            return;
        };
        let target = stack[index].clone();
        match self.navigate_to(side, target.plugin, target.path, target.selected, false) {
            Ok(()) => {
                let panel = &mut self.panels[side];
                let tab = &mut panel.tabs[panel.active_tab];
                let (from, to) = if back {
                    (&mut tab.back, &mut tab.forward)
                } else {
                    (&mut tab.forward, &mut tab.back)
                };
                from.truncate(index);
                to.push(here);
            }
            Err(error) => self.message = format!("Could not open folder: {error}"),
        }
    }

    fn folder_to_panel(&mut self, to: usize) {
        let src = &self.panels[1 - to];
        let host = &self.hosts[src.plugin];
        let under_cursor = if to == self.active {
            None
        } else if src.listing.parent.is_some() && src.cursor == 0 {
            src.listing
                .parent
                .clone()
                .or_else(|| path::parent(&src.listing.path, &host.info.sep))
        } else {
            src.cursor
                .checked_sub(usize::from(src.listing.parent.is_some()))
                .and_then(|index| src.listing.get(index))
                .filter(|row| row.entry.is_dir())
                .map(|row| {
                    if src.listing.path.is_empty() && !host.info.local {
                        format!("{}{}", host.info.sep, row.entry.name)
                    } else {
                        path::join(&src.listing.path, &row.entry.name, &host.info.sep)
                    }
                })
        };
        let selected = if under_cursor.is_none() {
            src.selected_name().map(str::to_owned)
        } else {
            None
        };
        let path = under_cursor.unwrap_or_else(|| src.listing.path.clone());
        let plugin = src.plugin;
        if self.panels[to].plugin != plugin || self.panels[to].listing.path != path {
            if let Err(error) = self.navigate_to(to, plugin, path, selected, true) {
                self.message = format!("Could not open folder: {error}");
            }
        }
    }

    pub fn activate_tab(&mut self, side: usize, index: usize) {
        if index >= self.panels[side].tabs.len() {
            return;
        }
        self.panels[side].reveal_tab = true;
        if index == self.panels[side].active_tab {
            return;
        }
        self.panels[side].sync_tab();
        let panel = &mut self.panels[side];
        panel.active_tab = index;
        let tab = &panel.tabs[index];
        let (plugin, path, selected) = (tab.plugin, tab.path.clone(), tab.selected.clone());
        if let Err(error) = self.navigate_to(side, plugin, path, selected, false) {
            self.message = format!("Could not activate tab: {error}");
        }
    }

    fn new_tab(&mut self, path: String, plugin: usize) {
        let side = self.active;
        self.panels[side].sync_tab();
        let panel = &mut self.panels[side];
        let index = panel.active_tab + 1;
        panel.tabs.insert(
            index,
            TabState {
                plugin,
                path: path.clone(),
                selected: None,
                back: Vec::new(),
                forward: Vec::new(),
            },
        );
        panel.active_tab = index;
        panel.reveal_tab = true;
        if let Err(error) = self.navigate_to(side, plugin, path, None, false) {
            self.message = format!("Could not create tab: {error}");
        }
    }

    fn new_tab_here(&mut self) {
        let panel = &self.panels[self.active];
        self.new_tab(panel.listing.path.clone(), panel.plugin);
    }

    fn selected_directory(&self) -> Option<String> {
        let panel = &self.panels[self.active];
        let host = &self.hosts[panel.plugin];
        if panel.listing.parent.is_some() && panel.cursor == 0 {
            return panel.listing.parent.clone();
        }
        let index = panel
            .cursor
            .checked_sub(usize::from(panel.listing.parent.is_some()))?;
        let row = panel.listing.get(index)?;
        if !row.entry.is_dir() {
            return None;
        }
        Some(if panel.listing.path.is_empty() && !host.info.local {
            format!("{}{}", host.info.sep, row.entry.name)
        } else {
            path::join(&panel.listing.path, &row.entry.name, &host.info.sep)
        })
    }

    fn open_in_new_tab(&mut self) {
        let Some(path) = self.selected_directory() else {
            return;
        };
        let plugin = self.panels[self.active].plugin;
        self.new_tab(path, plugin);
    }

    fn close_tab(&mut self) {
        let side = self.active;
        let index = self.panels[side].active_tab;
        self.close_tab_at(side, index);
    }

    pub fn close_tab_at(&mut self, side: usize, index: usize) {
        if side >= self.panels.len() {
            return;
        }
        if index >= self.panels[side].tabs.len() {
            return;
        }
        if self.panels[side].tabs.len() == 1 {
            self.message = "The last tab can't be closed".into();
            return;
        }
        self.cancel_tab_drag();
        self.active = side;
        let panel = &mut self.panels[side];
        panel.sync_tab();
        let active = panel.active_tab;
        let close_active = active == index;
        let closed = panel.tabs.remove(index);
        self.closed_tabs.push((side, closed));
        if self.closed_tabs.len() > 20 {
            self.closed_tabs.remove(0);
        }
        panel.active_tab = if index < active {
            active - 1
        } else if close_active {
            index.min(panel.tabs.len() - 1)
        } else {
            active
        };
        panel.tab_offset = panel.tab_offset.min(panel.tabs.len() - 1);
        panel.reveal_tab = true;
        if close_active {
            let tab = &panel.tabs[panel.active_tab];
            let (plugin, path, selected) = (tab.plugin, tab.path.clone(), tab.selected.clone());
            if let Err(error) = self.navigate_to(side, plugin, path, selected, false) {
                self.message = format!("Could not switch tabs: {error}");
            }
        }
    }

    fn reopen_tab(&mut self) {
        let Some((side, tab)) = self.closed_tabs.pop() else {
            self.message = "No closed tabs to reopen".into();
            return;
        };
        self.active = side;
        let panel = &mut self.panels[side];
        panel.sync_tab();
        let index = panel.active_tab + 1;
        panel.tabs.insert(index, tab);
        panel.active_tab = index;
        panel.reveal_tab = true;
        let tab = &panel.tabs[index];
        let (plugin, path, selected) = (tab.plugin, tab.path.clone(), tab.selected.clone());
        if let Err(error) = self.navigate_to(side, plugin, path, selected, false) {
            self.message = format!("Could not reopen tab: {error}");
        }
    }

    fn move_tab(&mut self, delta: isize) {
        let side = self.active;
        let panel = &mut self.panels[side];
        let target = panel.active_tab as isize + delta;
        if !(0..panel.tabs.len() as isize).contains(&target) {
            return;
        }
        panel.sync_tab();
        let tab = panel.tabs.remove(panel.active_tab);
        panel.tabs.insert(target as usize, tab);
        panel.active_tab = target as usize;
        panel.reveal_tab = true;
    }

    pub fn begin_tab_drag(&mut self, side: usize, index: usize, column: u16, row: u16) {
        if side >= self.panels.len() || index >= self.panels[side].tabs.len() {
            return;
        }
        self.last_panel_click = None;
        self.activate_tab(side, index);
        self.panels[side].reveal_tab = false;
        self.tab_drag = Some((side, index));
        self.tab_drag_position = Some((column, row));
        self.last_drag_scroll = None;
    }

    pub fn update_tab_drag_position(&mut self, column: u16, row: u16) {
        if self.tab_drag.is_some() {
            self.tab_drag_position = Some((column, row));
        }
    }

    pub fn tab_drag_preview(&self) -> Option<(usize, usize, u16, u16)> {
        let (side, index) = self.tab_drag?;
        let (column, row) = self.tab_drag_position?;
        let _tab = self.panels.get(side)?.tabs.get(index)?;
        Some((side, index, column, row))
    }

    pub fn auto_scroll_dragged_tab(&mut self, side: usize, delta: isize) {
        if !self
            .tab_drag
            .is_some_and(|(drag_side, _)| drag_side == side)
        {
            return;
        }
        let now = Instant::now();
        if self
            .last_drag_scroll
            .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(180))
        {
            self.mouse_tabs_scroll(side, delta);
            self.last_drag_scroll = Some(now);
        }
    }

    pub fn finish_tab_drag(&mut self, side: usize, index: usize) {
        if let Some((from_side, from)) = self.tab_drag.take() {
            self.panels[from_side].reveal_tab = true;
            if from_side == side
                && from != index
                && from < self.panels[side].tabs.len()
                && index < self.panels[side].tabs.len()
            {
                let panel = &mut self.panels[side];
                let active = panel.active_tab;
                let tab = panel.tabs.remove(from);
                panel.tabs.insert(index, tab);
                panel.active_tab = if active == from {
                    index
                } else if from < active && active <= index {
                    active - 1
                } else if index <= active && active < from {
                    active + 1
                } else {
                    active
                };
                panel.tab_offset = panel.tab_offset.min(panel.tabs.len() - 1);
            }
        }
        self.tab_drag_position = None;
        self.last_drag_scroll = None;
    }

    pub fn cancel_tab_drag(&mut self) {
        if let Some((side, _)) = self.tab_drag.take() {
            self.panels[side].reveal_tab = true;
        }
        self.tab_drag_position = None;
        self.last_drag_scroll = None;
    }

    pub fn mouse_panel_click(&mut self, side: usize, cursor: usize, button: MouseButton) {
        let now = Instant::now();
        self.active = side;
        self.panels[side].cursor = cursor.min(self.panels[side].len().saturating_sub(1));
        self.panels[side].manual_scroll = false;
        self.panels[side].pending_select = None;
        match button {
            MouseButton::Middle => {
                self.last_panel_click = None;
                self.open_in_new_tab();
            }
            MouseButton::Left => {
                let double = self
                    .last_panel_click
                    .is_some_and(|(last_side, last_cursor, at)| {
                        last_side == side
                            && last_cursor == cursor
                            && now.duration_since(at) <= Duration::from_millis(450)
                    });
                self.last_panel_click = if double {
                    None
                } else {
                    Some((side, cursor, now))
                };
                if double {
                    self.enter();
                }
            }
            _ => self.last_panel_click = None,
        }
    }

    pub fn mouse_panel_scroll(&mut self, side: usize, delta: isize) {
        self.active = side;
        let panel = &mut self.panels[side];
        panel.pending_select = None;
        panel.manual_scroll = true;
        let max_offset = panel.len().saturating_sub(panel.page);
        panel.offset = panel.offset.saturating_add_signed(delta).min(max_offset);
    }

    pub fn mouse_tabs_scroll(&mut self, side: usize, delta: isize) {
        self.active = side;
        let panel = &mut self.panels[side];
        panel.reveal_tab = false;
        panel.tab_offset = panel
            .tab_offset
            .saturating_add_signed(delta)
            .min(panel.tabs.len().saturating_sub(1));
    }

    fn swap_panels(&mut self) {
        self.panels.swap(0, 1);
        for pending in self.pending.values_mut() {
            if let Pending::List(side) = pending {
                *side = 1 - *side;
            }
        }
        for (side, _) in &mut self.closed_tabs {
            *side = 1 - *side;
        }
    }

    fn run_palette(&mut self, action: PaletteAction) -> bool {
        match action {
            PaletteAction::Open => self.enter(),
            PaletteAction::GoUp => self.go_up(),
            PaletteAction::GoHome => {
                let panel = &self.panels[self.active];
                let (plugin, home) = (panel.plugin, self.hosts[panel.plugin].info.home.clone());
                self.try_navigate(self.active, plugin, home);
            }
            PaletteAction::Back => self.go_history(true),
            PaletteAction::Forward => self.go_history(false),
            PaletteAction::Refresh => {
                let panel = &self.panels[self.active];
                let (plugin, path, selected) = (
                    panel.plugin,
                    panel.listing.path.clone(),
                    panel.selected_name().map(str::to_owned),
                );
                if let Err(error) = self.navigate_to(self.active, plugin, path, selected, false) {
                    self.message = format!("Could not refresh folder: {error}");
                }
            }
            PaletteAction::SwitchPanel => self.active = 1 - self.active,
            PaletteAction::Places => self.open_places(self.active),
            PaletteAction::NewTab => self.new_tab_here(),
            PaletteAction::OpenInNewTab => self.open_in_new_tab(),
            PaletteAction::CloseTab => self.close_tab(),
            PaletteAction::ReopenTab => self.reopen_tab(),
            PaletteAction::NextTab => {
                let n = self.panels[self.active].tabs.len();
                self.activate_tab(self.active, (self.panels[self.active].active_tab + 1) % n);
            }
            PaletteAction::PreviousTab => {
                let n = self.panels[self.active].tabs.len();
                let index = (self.panels[self.active].active_tab + n - 1) % n;
                self.activate_tab(self.active, index);
            }
            PaletteAction::SwapPanels => {
                self.swap_panels();
            }
            PaletteAction::File(action) => self.start_file_action(action, false),
            PaletteAction::Properties => self.start_properties(),
            PaletteAction::SelectAll => self.select_all(),
            PaletteAction::Quit => return self.can_quit(),
        }
        false
    }

    fn palette_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => self.palette = None,
            KeyCode::Up => {
                if let Some(palette) = &mut self.palette {
                    palette.cursor = palette.cursor.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if let Some(palette) = &mut self.palette {
                    let len = palette.matches().len();
                    palette.cursor = (palette.cursor + 1).min(len.saturating_sub(1));
                }
            }
            KeyCode::PageUp | KeyCode::Home => {
                if let Some(palette) = &mut self.palette {
                    palette.cursor = 0;
                }
            }
            KeyCode::PageDown | KeyCode::End => {
                if let Some(palette) = &mut self.palette {
                    palette.cursor = palette.matches().len().saturating_sub(1);
                }
            }
            KeyCode::Backspace => {
                if let Some(palette) = &mut self.palette {
                    palette.query.pop();
                    palette.cursor = 0;
                }
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(palette) = &mut self.palette {
                    palette.query.push(c);
                    palette.cursor = 0;
                }
            }
            KeyCode::Enter => {
                let action = self.palette.as_ref().and_then(|palette| {
                    let matches = palette.matches();
                    matches
                        .get(palette.cursor)
                        .map(|&index| PALETTE_COMMANDS[index].action)
                });
                self.palette = None;
                if action.is_some_and(|action| self.run_palette(action)) {
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn open_places(&mut self, side: usize) {
        self.places_generation += 1;
        let generation = self.places_generation;
        self.places = Some(Places {
            side,
            cursor: 0,
            generation,
            groups: BTreeMap::new(),
            moved: false,
        });
        for (plugin, host) in self.hosts.iter().enumerate() {
            if host.info.supports(xcmd_protocol::op::ROOTS) {
                let id = host.next_id();
                match host.send(&Request::Roots { id }) {
                    Ok(()) => {
                        self.pending
                            .insert(id, Pending::Roots { generation, plugin });
                    }
                    Err(error) => self.message = format!("Could not load places: {error}"),
                }
            }
        }
    }

    fn close_places(&mut self) {
        self.places = None;
        let requests: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&id, pending)| match pending {
                Pending::Roots { plugin, .. } => Some((id, *plugin)),
                _ => None,
            })
            .collect();
        for (id, plugin) in requests {
            self.hosts[plugin].cancel(id);
            self.pending.remove(&id);
            self.forms.retain(|form| form.id != id);
        }
    }

    pub fn poll(&mut self) {
        for plugin in 0..self.hosts.len() {
            for event in self.hosts[plugin].drain() {
                match event {
                    HostEvent::Response(response) => self.response(plugin, response),
                    HostEvent::RequestFinished(id) => self.forms.retain(|form| form.id != id),
                    HostEvent::Exited => {
                        let message = format!("{} plugin stopped", self.hosts[plugin].info.name);
                        self.message = message.clone();
                        if self.operation_uses_plugin(plugin) {
                            self.cancel_operation();
                            if !self.operation_has_worker() {
                                self.finish_operation(
                                    Some(
                                        "Plugin stopped; the operation's outcome is uncertain"
                                            .into(),
                                    ),
                                    None,
                                );
                            }
                        }
                        for panel in &mut self.panels {
                            if panel.plugin == plugin {
                                panel.listing.fail(message.clone());
                                if let Some(id) = panel.request.take() {
                                    self.pending.remove(&id);
                                }
                            }
                        }
                        self.forms.retain(|form| form.plugin != plugin);
                    }
                }
            }
        }
        self.forms.retain(|form| match form.target {
            FormTarget::Operation(_) => true,
            FormTarget::Ask => self.pending.contains_key(&form.id),
            FormTarget::Plugin => self.hosts[form.plugin].is_form_active(form.id, form.q),
        });
        self.poll_operation();
    }

    fn response(&mut self, plugin: usize, response: Response) {
        let id = response.id();
        if let Response::Form {
            q,
            title,
            message,
            sections,
            fields,
            choices,
            ..
        } = response
        {
            if self.hosts[plugin].is_form_active(id, q) {
                self.forms.retain(|form| form.id != id);
                self.forms.push_back(Form {
                    plugin,
                    id,
                    q,
                    title,
                    message,
                    sections,
                    fields,
                    choices,
                    focus: 0,
                    scroll: None,
                    error: None,
                    target: FormTarget::Plugin,
                });
            }
            return;
        }
        match response {
            Response::Ask {
                q,
                kind,
                name,
                message,
                choices,
                ..
            } => {
                if matches!(self.pending.get(&id), Some(Pending::Operation)) {
                    self.forms.retain(|form| form.id != id);
                    self.forms.push_back(Form {
                        plugin,
                        id,
                        q,
                        title: name,
                        message,
                        sections: Vec::new(),
                        fields: Vec::new(),
                        focus: ask::default_choice(&kind, &choices).unwrap_or(0),
                        choices,
                        scroll: None,
                        error: None,
                        target: FormTarget::Ask,
                    });
                }
            }
            response @ Response::Progress { .. } => self.operation_progress(&response),
            Response::Props { items, .. } => self.props_values(id, items),
            Response::Roots {
                group, path, items, ..
            } => {
                if let (Some(Pending::Roots { generation, .. }), Some(places)) =
                    (self.pending.get(&id), &mut self.places)
                {
                    if places.generation == *generation {
                        places.replace(
                            plugin,
                            group,
                            path,
                            items,
                            &self.panels[places.side].location(),
                        );
                    }
                }
            }
            Response::Location { path, parent, .. } => {
                if let Some(Pending::List(side)) = self.pending.get(&id) {
                    let listing = &mut self.panels[*side].listing;
                    listing.path = path;
                    listing.parent = parent;
                }
            }
            Response::Items { items, .. } => {
                if let Some(Pending::List(side)) = self.pending.get(&id) {
                    self.panels[*side].listing.apply_items(items);
                    self.panels[*side].refresh_view();
                }
            }
            Response::Done {
                path, parent, name, ..
            } => {
                if matches!(self.pending.get(&id), Some(Pending::Operation)) {
                    self.finish_operation(None, name);
                } else if matches!(self.pending.get(&id), Some(Pending::Props { .. })) {
                    if let Some(Pending::Props { plugin, path, sel }) = self.pending.remove(&id) {
                        self.open_properties_form(plugin, path, *sel);
                    }
                } else if let Some(Pending::List(side)) = self.pending.remove(&id) {
                    let panel = &mut self.panels[side];
                    panel.request = None;
                    if let Some(path) = path {
                        panel.listing.path = path;
                    }
                    panel.listing.finish(parent);
                    panel.refresh_view();
                    panel.pending_select = None;
                } else {
                    self.pending.remove(&id);
                }
                self.forms.retain(|form| form.id != id);
            }
            Response::Error { message, .. } => {
                if matches!(self.pending.get(&id), Some(Pending::Operation)) {
                    self.finish_operation(Some(message), None);
                    return;
                } else if let Some(Pending::List(side)) = self.pending.remove(&id) {
                    self.panels[side].request = None;
                    self.panels[side].listing.fail(message.clone());
                } else {
                    self.pending.remove(&id);
                }
                self.forms.retain(|form| form.id != id);
                self.message = format!("{}: {message}", self.hosts[plugin].info.name);
            }
            _ => {}
        }
    }

    fn enter(&mut self) {
        let side = self.active;
        let panel = &self.panels[side];
        let plugin = panel.plugin;
        if panel.listing.parent.is_some() && panel.cursor == 0 {
            self.go_up();
            return;
        }
        let index = panel
            .cursor
            .saturating_sub(usize::from(panel.listing.parent.is_some()));
        if let Some(row) = panel.listing.get(index) {
            if !row.entry.is_dir() {
                self.message = "Opening files is not implemented in this milestone".into();
                return;
            }
            let host = &self.hosts[plugin];
            let target = if panel.listing.path.is_empty() && !host.info.local {
                format!("{}{}", host.info.sep, row.entry.name)
            } else {
                path::join(&panel.listing.path, &row.entry.name, &host.info.sep)
            };
            self.try_navigate(side, plugin, target);
        }
    }

    fn form_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            let form = self.forms.pop_front().expect("form");
            if !matches!(form.target, FormTarget::Operation(_)) {
                self.hosts[form.plugin].cancel(form.id);
                if self.is_operation_form(form.plugin, form.id) {
                    self.cancel_operation();
                } else {
                    self.pending.remove(&form.id);
                    for panel in &mut self.panels {
                        if panel.request == Some(form.id) {
                            panel.request = None;
                            panel.listing.cancel();
                        }
                    }
                }
            }
            return;
        }
        let form = self.forms.front_mut().expect("form");
        let rows = form.rows();
        let count = rows.len();
        let row = rows.get(form.focus).copied();
        let field = match row {
            Some(FormRow::Field(i)) => Some(i),
            _ => None,
        };
        match key.code {
            KeyCode::Down | KeyCode::Up if key.modifiers == KeyModifiers::CONTROL => {
                if let Some(i) = field {
                    form.suggest(i, key.code == KeyCode::Down);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') if matches!(row, Some(FormRow::Section(_))) => {
                if let Some(FormRow::Section(i)) = row {
                    form.sections[i].open = !form.sections[i].open;
                    form.scroll = None;
                }
            }
            KeyCode::Tab | KeyCode::Down if count > 0 => {
                form.focus = (form.focus + 1) % count;
                form.scroll = None;
            }
            KeyCode::BackTab | KeyCode::Up if count > 0 => {
                form.focus = (form.focus + count - 1) % count;
                form.scroll = None;
            }
            KeyCode::PageUp => form.scroll = Some(form.scroll.unwrap_or(0).saturating_sub(5)),
            KeyCode::PageDown => form.scroll = Some(form.scroll.unwrap_or(0).saturating_add(5)),
            KeyCode::Backspace if field.is_some() => {
                form.fields[field.unwrap_or_default()].value.pop();
                form.error = None;
            }
            KeyCode::Char('a' | 'A') if key.modifiers == KeyModifiers::CONTROL && field.is_some() => {
                wipe(&mut form.fields[field.unwrap_or_default()].value);
                form.error = None;
            }
            KeyCode::Char(c)
                if field.is_some()
                    && !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                form.fields[field.unwrap_or_default()].value.push(c);
                form.error = None;
            }
            KeyCode::Enter => {
                // In a field, the first choice.
                let choice = match row {
                    Some(FormRow::Choice(i)) => i,
                    _ => 0,
                };
                if let FormTarget::Operation(draft) = &form.target {
                    let Some(choice) = form.choices.get(choice) else {
                        return;
                    };
                    if choice.key == "cancel" {
                        self.forms.pop_front();
                        return;
                    }
                    if let Err(error) = form.validate() {
                        form.error = Some(error);
                        return;
                    }
                    let draft = draft.clone();
                    let id = form.id;
                    let values = form
                        .fields
                        .iter()
                        .map(|field| (field.key.clone(), field.value.clone()))
                        .collect();
                    match self.submit_operation(id, draft, values) {
                        Ok(()) => {
                            self.forms.pop_front();
                        }
                        Err(error) => self.forms.front_mut().expect("form").error = Some(error),
                    }
                    return;
                }
                if let Err(error) = form.validate() {
                    form.error = Some(error);
                } else if let Some(choice) = form.choices.get(choice) {
                    // A question of a copy between plugins goes to its worker.
                    if matches!(form.target, FormTarget::Ask) {
                        let operation = self.operation.as_ref().filter(|operation| operation.id == form.id);
                        if let Some(answers) = operation.and_then(|operation| operation.answers.as_ref()) {
                            // (A worker that is gone has sent why it ended.)
                            let _ = answers.send((form.q, choice.key.clone(), false));
                            self.forms.pop_front();
                            return;
                        }
                    }
                    let host = &self.hosts[form.plugin];
                    let values = form
                        .fields
                        .iter()
                        .map(|field| (field.key.clone(), field.value.clone()))
                        .collect();
                    let mut request = match form.target {
                        FormTarget::Ask => Request::Answer {
                            id: host.next_id(),
                            target: form.id,
                            q: form.q,
                            choice: choice.key.clone(),
                            all: false,
                        },
                        _ => Request::FormAnswer {
                            id: host.next_id(),
                            target: form.id,
                            q: form.q,
                            choice: choice.key.clone(),
                            values,
                        },
                    };
                    let sent = host.send(&request);
                    if let Request::FormAnswer { values, .. } = &mut request {
                        for value in values.values_mut() {
                            wipe(value);
                        }
                    }
                    match sent {
                        Ok(()) => {
                            self.forms.pop_front();
                        }
                        Err(error) => form.error = Some(format!("Could not answer form: {error}")),
                    }
                } else {
                    form.error = Some("The plugin supplied no choices".into());
                }
            }
            _ => {}
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> bool {
        if !self.forms.is_empty() {
            self.form_key(key);
            return false;
        }
        if self.palette.is_some() {
            return self.palette_key(key);
        }
        if let Some(places) = &mut self.places {
            if key.modifiers != KeyModifiers::NONE
                && !(key.modifiers == KeyModifiers::SHIFT
                    && matches!(key.code, KeyCode::Char(c) if c.is_alphanumeric()))
            {
                return false;
            }
            match key.code {
                KeyCode::Esc | KeyCode::Tab => self.close_places(),
                KeyCode::Up if !places.entries().is_empty() => {
                    places.moved = true;
                    places.cursor =
                        (places.cursor + places.entries().len() - 1) % places.entries().len();
                }
                KeyCode::Down => {
                    places.moved = true;
                    let len = places.entries().len();
                    if len > 0 {
                        places.cursor = (places.cursor + 1) % len;
                    }
                }
                KeyCode::Home | KeyCode::PageUp => {
                    places.moved = true;
                    places.cursor = 0;
                }
                KeyCode::End | KeyCode::PageDown => {
                    places.moved = true;
                    places.cursor = places.entries().len().saturating_sub(1);
                }
                KeyCode::Char(c) if c.is_alphanumeric() => {
                    places.moved = true;
                    let matches: Vec<_> = places
                        .entries()
                        .iter()
                        .enumerate()
                        .filter(|(_, place)| {
                            place
                                .name
                                .trim_start()
                                .to_lowercase()
                                .starts_with(&c.to_lowercase().to_string())
                        })
                        .map(|(index, _)| index)
                        .collect();
                    if matches.len() == 1 {
                        places.cursor = matches[0];
                    } else if !matches.is_empty() {
                        places.cursor = matches
                            .iter()
                            .copied()
                            .find(|&index| index > places.cursor)
                            .unwrap_or(matches[0]);
                    }
                    if matches.len() != 1 {
                        return false;
                    }
                    self.choose_place();
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    self.choose_place();
                }
                _ => {}
            }
            return false;
        }
        let modifiers = key.modifiers;
        match (key.code, modifiers) {
            (KeyCode::F(1), KeyModifiers::NONE) => {
                self.palette = Some(Palette::default());
            }
            (KeyCode::Char('p' | 'P'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.palette = Some(Palette::default());
            }
            (KeyCode::F(10), KeyModifiers::NONE) | (KeyCode::Char('q'), KeyModifiers::CONTROL) => {
                return self.can_quit()
            }
            (KeyCode::F(2), KeyModifiers::NONE) => {
                self.start_file_action(FileAction::Rename, false)
            }
            (KeyCode::Enter, KeyModifiers::ALT) => self.start_properties(),
            (KeyCode::F(5), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.start_file_action(FileAction::Copy, modifiers == KeyModifiers::SHIFT)
            }
            (KeyCode::F(6), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.start_file_action(FileAction::Move, modifiers == KeyModifiers::SHIFT)
            }
            (KeyCode::F(7), KeyModifiers::NONE) => self.start_file_action(FileAction::Mkdir, false),
            (KeyCode::F(8) | KeyCode::Delete, KeyModifiers::NONE | KeyModifiers::SHIFT) => self
                .start_file_action(
                    FileAction::Delete {
                        permanent: modifiers == KeyModifiers::SHIFT,
                    },
                    false,
                ),
            (KeyCode::Esc, KeyModifiers::NONE) => self.cancel_operation(),
            (KeyCode::Insert, KeyModifiers::NONE) => self.toggle_mark(true),
            (KeyCode::Char(' '), KeyModifiers::NONE) => self.toggle_mark(false),
            (KeyCode::Char('a' | 'A'), KeyModifiers::CONTROL) => self.select_all(),
            (KeyCode::Char('a' | 'A'), modifiers)
                if modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                self.panels[self.active].marked.clear()
            }
            (KeyCode::F(1), KeyModifiers::ALT) => self.open_places(0),
            (KeyCode::F(2), KeyModifiers::ALT) => self.open_places(1),
            (KeyCode::F(9), KeyModifiers::NONE) => self.open_places(self.active),
            (KeyCode::Tab | KeyCode::BackTab, modifiers)
                if modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                let len = self.panels[self.active].tabs.len();
                let index = (self.panels[self.active].active_tab + len - 1) % len;
                self.activate_tab(self.active, index);
            }
            (KeyCode::Tab | KeyCode::BackTab, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.active = 1 - self.active
            }
            (KeyCode::Tab, KeyModifiers::CONTROL) => {
                let index =
                    (self.panels[self.active].active_tab + 1) % self.panels[self.active].tabs.len();
                self.activate_tab(self.active, index);
            }
            (KeyCode::Char('T'), modifiers)
                if modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                self.reopen_tab()
            }
            (KeyCode::Char('t' | 'T'), KeyModifiers::CONTROL) => self.new_tab_here(),
            (KeyCode::Char('w' | 'W'), KeyModifiers::CONTROL) => self.close_tab(),
            (KeyCode::Char(c @ '1'..='8'), KeyModifiers::CONTROL) => {
                let index = (c as usize) - ('1' as usize);
                self.activate_tab(
                    self.active,
                    index.min(self.panels[self.active].tabs.len() - 1),
                );
            }
            (KeyCode::Char('9'), KeyModifiers::CONTROL) => {
                self.activate_tab(self.active, self.panels[self.active].tabs.len() - 1);
            }
            (KeyCode::PageUp, modifiers)
                if modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                self.move_tab(-1)
            }
            (KeyCode::PageDown, modifiers)
                if modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT) =>
            {
                self.move_tab(1)
            }
            (KeyCode::Up, KeyModifiers::CONTROL) => self.open_in_new_tab(),
            (
                KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End,
                KeyModifiers::NONE,
            )
            | (KeyCode::Home | KeyCode::End, KeyModifiers::CONTROL) => {
                let panel = &mut self.panels[self.active];
                panel.pending_select = None;
                panel.manual_scroll = false;
                panel.cursor = match key.code {
                    KeyCode::Up => panel.cursor.saturating_sub(1),
                    KeyCode::Down => panel.cursor.saturating_add(1),
                    KeyCode::PageUp => panel.cursor.saturating_sub(panel.page),
                    KeyCode::PageDown => panel.cursor.saturating_add(panel.page),
                    KeyCode::Home => 0,
                    KeyCode::End => panel.len().saturating_sub(1),
                    _ => unreachable!(),
                }
                .min(panel.len().saturating_sub(1));
            }
            (KeyCode::Enter | KeyCode::Right, KeyModifiers::NONE)
            | (KeyCode::PageDown, KeyModifiers::CONTROL) => self.enter(),
            (KeyCode::Backspace | KeyCode::Left, KeyModifiers::NONE)
            | (KeyCode::PageUp, KeyModifiers::CONTROL)
            | (KeyCode::Up, KeyModifiers::ALT) => self.go_up(),
            (KeyCode::Left, KeyModifiers::ALT) => self.go_history(true),
            (KeyCode::Right, KeyModifiers::ALT) => self.go_history(false),
            (KeyCode::Left, KeyModifiers::CONTROL) => self.folder_to_panel(0),
            (KeyCode::Right, KeyModifiers::CONTROL) => self.folder_to_panel(1),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.swap_panels();
            }
            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                let panel = &self.panels[self.active];
                let selected = panel.selected_name().map(str::to_owned);
                if let Err(error) = self.navigate_to(
                    self.active,
                    panel.plugin,
                    panel.listing.path.clone(),
                    selected,
                    true,
                ) {
                    self.message = format!("Could not open folder: {error}");
                }
            }
            _ => {}
        }
        false
    }

    fn choose_place(&mut self) {
        if let Some(places) = &self.places {
            let selected = places
                .entries()
                .get(places.cursor)
                .map(|entry| (*entry).clone());
            let side = places.side;
            if let Some(place) = selected {
                self.close_places();
                self.active = side;
                self.try_navigate(side, place.plugin, place.path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_preserve_empty_plugin_roots_and_replace_old_entries() {
        let mut places = Places {
            side: 0,
            cursor: 0,
            generation: 1,
            groups: BTreeMap::new(),
            moved: false,
        };
        let current = TabLocation {
            plugin: 1,
            path: "/server/home".into(),
            selected: None,
        };
        places.replace(
            1,
            "SFTP".into(),
            Some(String::new()),
            vec![Root::new("/server", "server", "network")],
            &current,
        );
        assert_eq!(places.entries()[0].path, "");
        assert_eq!(places.entries()[1].path, "/server");
        assert_eq!(places.cursor, 1);
        places.cursor = 1;
        places.moved = true;
        places.replace(1, "SFTP".into(), Some(String::new()), vec![], &current);
        assert_eq!(places.entries().len(), 1);
        assert_eq!(places.cursor, 0);
    }

    #[test]
    fn required_form_fields_reject_blank_values() {
        let mut form = Form {
            plugin: 0,
            id: 1,
            q: 1,
            title: String::new(),
            message: String::new(),
            sections: Vec::new(),
            fields: vec![FormField {
                key: "host".into(),
                label: "Host".into(),
                value: String::new(),
                secret: false,
                required: true,
                ..Default::default()
            }],
            choices: vec![Choice::new("ok", "OK")],
            focus: 0,
            scroll: None,
            error: None,
            target: FormTarget::Plugin,
        };
        assert_eq!(form.validate().unwrap_err(), "Host is required");
        form.fields[0].value = "server".into();
        assert!(form.validate().is_ok());
    }

    #[test]
    fn form_sections_open_and_suggestions_fill_in() {
        let field = |key: &str, section: Option<&str>| FormField {
            key: key.into(),
            label: key.into(),
            section: section.map(Into::into),
            ..Default::default()
        };
        let known = |host: &str, user: &str| xcmd_protocol::Suggestion {
            label: format!("{user}@{host}"),
            values: [("host".to_owned(), host.to_owned()), ("user".to_owned(), user.to_owned())].into(),
        };
        let mut form = Form {
            plugin: 0,
            id: 1,
            q: 1,
            title: String::new(),
            message: String::new(),
            sections: vec![FormSection { key: "ssh".into(), label: "SSH tunnel".into(), ..Default::default() }],
            fields: vec![
                FormField { suggestions: vec![known("one", "ann"), known("two", "bob")], ..field("host", Some("ssh")) },
                field("server", None),
                field("user", Some("ssh")),
            ],
            choices: vec![Choice::new("ok", "OK")],
            focus: 0,
            scroll: None,
            error: None,
            target: FormTarget::Plugin,
        };
        use FormRow::{Choice as Button, Field, Section};
        assert_eq!(form.rows(), [Field(1), Section(0), Button(0)]);
        form.sections[0].open = true;
        assert_eq!(form.rows(), [Field(1), Section(0), Field(0), Field(2), Button(0)]);
        let values = |form: &Form| [0, 2].map(|i: usize| form.fields[i].value.clone());
        form.suggest(0, true);
        assert_eq!(values(&form), ["one", "ann"]);
        form.suggest(0, true);
        assert_eq!(values(&form), ["two", "bob"]);
        form.suggest(0, true);
        assert_eq!(values(&form), ["one", "ann"], "round again");
        form.suggest(0, false);
        assert_eq!(values(&form), ["two", "bob"]);
        form.fields[0].value = "typed".into();
        form.suggest(0, false);
        assert_eq!(values(&form), ["two", "bob"], "from the end, with none filled in");
    }
}
