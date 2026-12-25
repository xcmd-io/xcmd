//! A tab's history: `Alt+←` / `Alt+→` step through it, `Alt+↓` lists it,
//! and part of it is saved with the tab.

use std::collections::HashSet;

use eframe::egui::{self, vec2, FontId, Id, Key, Modifiers, Rect, Sense};

use super::{XcmdApp, BOOKMARKS, HISTORY, UNKNOWN};
use crate::drives::PlaceIcon;
use crate::panel::Visit;
use crate::settings::SavedVisit;
use crate::theme::Theme;

/// How many places each way are saved with a tab.
const SAVED: usize = 20;

const WIDTH: f32 = 440.0;
const ROW: f32 = 24.0;
const MAX_ROWS: usize = 16;

/// The list of a tab's history, while it is open.
pub(super) struct HistoryMenu {
    /// The tab it is of.
    uid: u64,
    rows: Vec<Row>,
    picked: usize,
    /// Opened, or moved in with the keyboard: the picked row is scrolled to.
    scroll: bool,
    rect: Option<Rect>,
}

#[cfg(test)]
impl HistoryMenu {
    pub(super) fn labels(&self) -> Vec<String> {
        self.rows.iter().map(|row| row.label.clone()).collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    label: String,
    icon: PlaceIcon,
    /// How to get there: back (or forward), and how many steps. None: here.
    to: Option<(bool, usize)>,
}

/// The steps to each place of `stack` (its last one is one step away), the
/// nearest first and each place once; not those `seen` already.
fn steps<'a>(stack: &'a [Visit], seen: &mut Vec<&'a Visit>) -> Vec<(usize, &'a Visit)> {
    let mut found = Vec::new();
    for (n, visit) in stack.iter().rev().enumerate() {
        if !seen.iter().any(|v| v.same(visit)) {
            seen.push(visit);
            found.push((n + 1, visit));
        }
    }
    found
}

/// Moves `n` places from the end of `from` over to `to`, with `here` in
/// between: the place to go to. As `n` single steps would.
fn step(from: &mut Vec<Visit>, to: &mut Vec<Visit>, here: Visit, n: usize) -> Option<Visit> {
    let at = from.len().checked_sub(n).filter(|_| n > 0)?;
    let mut passed = from.split_off(at);
    let target = passed.remove(0);
    to.push(here);
    to.extend(passed.into_iter().rev());
    if to.len() > HISTORY {
        to.drain(..to.len() - HISTORY);
    }
    Some(target)
}

impl XcmdApp {
    /// Alt+← / Alt+→: the folder this tab showed before / after, with the
    /// cursor on the item it was on then.
    /// A search in the history shows again: its items as they were kept
    /// (with the folders' listings), or the offer to search again.
    pub(super) fn go_history(&mut self, idx: usize, back: bool) {
        // Compare mode: both tabs together, if both places pair up.
        if self.compared(self.panel(idx).uid) && self.compare_history(back) {
            return;
        }
        // Entries for the place shown now (left and come back to) are
        // dropped, as are those of plugins that are gone or turned off.
        let mut gone: Option<usize> = None;
        loop {
            let p = self.panel(idx);
            let stack = if back { &p.back } else { &p.forward };
            let Some((plugin, here)) = stack.last().map(|next| (next.plugin, next.same(&p.visit()))) else {
                if let Some(plugin) = gone {
                    let name = self.plugin_name(&self.plugin_keys[plugin]);
                    self.toast(format!("The {name} plugin is not available"));
                }
                return;
            };
            if !here {
                if self.can_show(plugin) || self.starting_plugins.contains_key(&plugin) {
                    break;
                }
                gone = Some(plugin);
            }
            let p = self.panel_mut(idx);
            if back { p.back.pop() } else { p.forward.pop() };
        }
        self.go_steps(idx, back, 1);
    }

    /// Whether places of `plugin` can be shown (it is started for that).
    fn can_show(&mut self, plugin: usize) -> bool {
        plugin == BOOKMARKS || self.ensure_started(plugin)
    }

    /// `n` places back or forward in the tab's history.
    fn go_steps(&mut self, idx: usize, back: bool, n: usize) {
        let p = self.panel(idx);
        let stack = if back { &p.back } else { &p.forward };
        let Some(plugin) = stack.len().checked_sub(n).and_then(|at| stack.get(at)).map(|v| v.plugin) else { return };
        // Nothing moves until the plugin can show it.
        if !self.can_show(plugin) {
            let name = self.plugin_name(&self.plugin_keys[plugin]);
            let why = if self.starting_plugins.contains_key(&plugin) { "is still starting" } else { "is not available" };
            return self.toast(format!("The {name} plugin {why}"));
        }
        let p = self.panel_mut(idx);
        let here = p.visit();
        let (from, to) = if back { (&mut p.back, &mut p.forward) } else { (&mut p.forward, &mut p.back) };
        let Some(visit) = step(from, to, here, n) else { return };
        p.history_nav = true;
        p.next_search = visit.search;
        let tab = self.sides[idx].current;
        self.navigate_plugin(idx, tab, visit.plugin, visit.path, None, visit.select);
    }

    // ----------------------------------------------------------- list --

    /// Alt+↓: the active tab's history as a list, below its path.
    pub(super) fn open_history(&mut self, ctx: &egui::Context) {
        let p = self.panel(self.active);
        let here = p.visit();
        let mut seen = vec![&here];
        let back = steps(&p.back, &mut seen);
        let forward = steps(&p.forward, &mut seen);
        if back.is_empty() && forward.is_empty() {
            return self.toast("This tab hasn't shown other folders yet");
        }
        let row = |visit: &Visit, to| Row { label: self.visit_label(visit), icon: self.visit_icon(visit), to };
        // As they were shown: the latest at the top.
        let mut rows: Vec<Row> = forward.iter().rev().map(|(n, v)| row(v, Some((false, *n)))).collect();
        let current = rows.len();
        rows.push(row(&here, None));
        rows.extend(back.iter().map(|(n, v)| row(v, Some((true, *n)))));
        let picked = if back.is_empty() { current - 1 } else { current + 1 };
        self.history_menu = Some(HistoryMenu { uid: p.uid, rows, picked, scroll: true, rect: None });
        self.announce("Folders this tab showed");
        ctx.request_repaint();
    }

    fn visit_label(&self, visit: &Visit) -> String {
        let place = match self.mount_parents.get(visit.plugin).and_then(Option::as_ref) {
            Some(mount) => format!("{}:{}", mount.display, visit.path),
            None => {
                let key = &self.plugin_keys[visit.plugin];
                match (key == crate::settings::LOCAL_KEY, visit.path.is_empty()) {
                    (true, true) => "Drives".to_owned(),
                    (true, false) => visit.path.clone(),
                    (false, true) => self.plugin_name(key),
                    (false, false) => format!("{} · {}", self.plugin_name(key), visit.path),
                }
            }
        };
        match &visit.search {
            Some(search) => format!("Search: {} in {place}", search.description),
            None => place,
        }
    }

    fn visit_icon(&self, visit: &Visit) -> PlaceIcon {
        self.location_icon(visit.plugin, &visit.path)
    }

    /// Draws the list, while it is open, and gives it the keys: it has the
    /// keyboard to itself, as the drive menu has.
    pub(super) fn show_history(&mut self, ctx: &egui::Context) {
        let Some(mut menu) = self.history_menu.take() else { return };
        let p = self.panel(self.active);
        // Its tab went, or the window lost the focus.
        if p.uid != menu.uid || !ctx.input(|i| i.focused) {
            return;
        }
        // Below the path's icon (at the window's corner before it is drawn).
        let anchor = if p.drives_button.is_positive() { p.drives_button } else { Rect::from_min_size(ctx.viewport_rect().min, vec2(1.0, 1.0)) };
        let last = menu.rows.len() - 1;
        let (down, up, home, end, enter, close) = ctx.input_mut(|i| {
            let keys = (
                i.count_and_consume_key(Modifiers::NONE, Key::ArrowDown),
                i.count_and_consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::Home) || i.consume_key(Modifiers::NONE, Key::PageUp),
                i.consume_key(Modifiers::NONE, Key::End) || i.consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Space),
                i.consume_key(Modifiers::NONE, Key::Escape) || i.consume_key(Modifiers::NONE, Key::Tab),
            );
            i.events.retain(|e| !matches!(e, egui::Event::Text(_) | egui::Event::Key { pressed: true, .. }));
            keys
        });
        if close {
            return;
        }
        if down + up > 0 || home || end {
            menu.picked = match (home, end) {
                (true, _) => 0,
                (_, true) => last,
                _ => (menu.picked + down).min(last).saturating_sub(up),
            };
            menu.scroll = true;
        }
        let mut go = enter.then_some(menu.picked);
        let theme = self.theme.clone();
        let shown = egui::Popup::new(Id::unique("xcmd-history"), ctx.clone(), anchor, egui::LayerId::background())
            .kind(egui::PopupKind::Menu)
            .open(true)
            .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
            .show(|ui| {
                ui.set_width(WIDTH);
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                let height = ROW * menu.rows.len().min(MAX_ROWS) as f32;
                egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).show(ui, |ui| {
                    for (k, row) in menu.rows.iter().enumerate() {
                        if draw(ui, &theme, menu.uid, k, row, &mut menu.picked, menu.scroll) {
                            go = Some(k);
                        }
                    }
                });
            });
        menu.scroll = false;
        menu.rect = shown.map(|s| s.response.rect);
        // A press anywhere else closes it (and does what it does there).
        let outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|at| !menu.rect.is_some_and(|r| r.contains(at))));
        if outside {
            return;
        }
        match go.map(|k| menu.rows[k].to) {
            Some(Some((back, n))) => self.go_steps(self.active, back, n),
            Some(None) => {} // here already
            None => self.history_menu = Some(menu),
        }
    }

    // ---------------------------------------------------------- saved --

    /// The nearest places of a tab's history as saved with it: not
    /// searches, nor folders in archives (which aren't open after a
    /// restart).
    pub(super) fn saved_visits(&self, stack: &[Visit]) -> Vec<SavedVisit> {
        let mut saved: Vec<SavedVisit> = Vec::new();
        for visit in stack.iter().rev() {
            if visit.search.is_some() || visit.plugin == UNKNOWN || self.mount_parents.get(visit.plugin).is_none_or(Option::is_some) {
                continue;
            }
            let plugin = self.plugin_keys[visit.plugin].clone();
            // (What was between two of them may have been left out.)
            if saved.last().is_some_and(|v| v.plugin == plugin && v.path == visit.path) {
                continue;
            }
            saved.push(SavedVisit { plugin, path: visit.path.clone(), select: visit.select.clone() });
            if saved.len() == SAVED {
                break;
            }
        }
        saved.reverse();
        saved
    }
}

/// A saved history as a tab has it; without the places of plugins that
/// aren't there any more.
pub(super) fn restored_visits(saved: Vec<SavedVisit>, plugin_keys: &[String]) -> Vec<Visit> {
    let known: HashSet<usize> = (0..plugin_keys.len()).filter(|&i| i != UNKNOWN).collect();
    saved
        .into_iter()
        .filter_map(|v| {
            let plugin = plugin_keys.iter().position(|key| *key == v.plugin).filter(|i| known.contains(i))?;
            Some(Visit { plugin, path: v.path, select: v.select, search: None })
        })
        .collect()
}

/// One row of the list; whether it was clicked.
fn draw(ui: &mut egui::Ui, theme: &Theme, uid: u64, k: usize, row: &Row, picked: &mut usize, scroll: bool) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
    let resp = ui.interact(rect, Id::unique(("xcmd-history-row", uid, k)), Sense::click());
    if resp.hovered() && ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
        *picked = k;
    }
    let lit = *picked == k;
    if lit {
        resp.request_focus();
        if scroll {
            resp.scroll_to_me(None);
        }
        ui.painter().rect_filled(rect, 4.0, ui.visuals().selection.bg_fill);
    }
    crate::drives::place_icon(ui.painter(), egui::pos2(rect.left() + 16.0, rect.center().y), theme, row.icon);
    // Where the tab is now stands out as what can't be gone to.
    let color = if row.to.is_none() { theme.muted } else { theme.text };
    let here = if row.to.is_none() { "  (here)" } else { "" };
    let note = ui.fonts_mut(|f| f.layout_no_wrap(here.to_owned(), FontId::proportional(13.0), theme.muted));
    let galley = crate::panel::elide_start(ui, &row.label, FontId::proportional(13.0), color, rect.width() - 40.0 - note.size().x);
    let at = egui::pos2(rect.left() + 32.0, rect.center().y - galley.size().y / 2.0);
    let width = galley.size().x;
    ui.painter().galley(at, galley, color);
    ui.painter().galley(at + vec2(width, 0.0), note, theme.muted);
    let spoken = format!("{}{here}", row.label);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, lit, &spoken));
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visits(names: &str) -> Vec<Visit> {
        names.chars().map(|c| Visit { plugin: 0, path: c.to_string(), select: None, search: None }).collect()
    }

    fn names(visits: &[Visit]) -> String {
        visits.iter().map(|v| v.path.as_str()).collect()
    }

    #[test]
    fn several_steps_are_as_single_ones() {
        let (mut back, mut forward) = (visits("abc"), visits("z"));
        assert!(step(&mut back, &mut forward, visits("h").remove(0), 4).is_none());
        assert!(step(&mut back, &mut forward, visits("h").remove(0), 0).is_none());
        assert_eq!(step(&mut back, &mut forward, visits("h").remove(0), 3).unwrap().path, "a");
        assert_eq!((names(&back).as_str(), names(&forward).as_str()), ("", "zhcb"));
        // And forward again, to where it was.
        assert_eq!(step(&mut forward, &mut back, visits("a").remove(0), 3).unwrap().path, "h");
        assert_eq!((names(&back).as_str(), names(&forward).as_str()), ("abc", "z"));
    }

    #[test]
    fn each_place_is_listed_once_at_its_nearest() {
        let (stack, here) = (visits("abachb"), visits("h").remove(0));
        let mut seen = vec![&here];
        let found: Vec<(usize, &str)> = steps(&stack, &mut seen).into_iter().map(|(n, v)| (n, v.path.as_str())).collect();
        assert_eq!(found, [(1, "b"), (3, "c"), (4, "a")]);
    }
}
