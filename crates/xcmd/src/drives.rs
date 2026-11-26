//! The drive menu: ▾ right after a tab strip's "+" (or Alt+F1 / Alt+F2)
//! lists the places to start from, grouped by plugin under a heading each
//! plugin chooses: local drives, buckets, or other places. Choosing one shows it in the panel's current
//! tab; Ctrl+Enter, Ctrl+click or a middle-click opens it in a new tab.
//!
//! The places of each plugin are remembered, so the menu shows them at once
//! when it opens again, while the plugins are asked again (a USB stick may
//! have come or gone).

use eframe::egui::{
    self, accesskit, pos2, vec2, Context, FontId, Id, Key, Margin, Modifiers, Order, Rect, Sense, Stroke,
};
use xcmd_protocol::Root;

use crate::theme::Theme;

const WIDTH: f32 = 300.0;
const ROW_H: f32 = 30.0;
const HEADING_H: f32 = 24.0;
/// The tab strip's font size: a place reads as it will on its tab.
const FONT: f32 = 13.0;

/// The places one plugin offers.
struct Group {
    plugin: usize,
    /// The heading, as the plugin names it (until it answers: its name).
    name: String,
    icon: crate::tabs::RootIcon,
    path: Option<String>,
    places: Vec<Root>,
    state: State,
}

#[derive(PartialEq)]
enum State {
    Loading,
    Done,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Heading(usize),
    Place(usize, usize),
}

struct Open {
    side: usize,
    /// The ▾ button the menu hangs from.
    anchor: Rect,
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
}

pub enum DriveAction {
    /// Show `path` of `plugin` in the side's current tab, or a new one.
    Go { side: usize, plugin: usize, path: String, new_tab: bool },
    Announce(String),
}

#[derive(Default)]
pub struct DriveMenu {
    open: Option<Open>,
    groups: Vec<Group>,
}

impl DriveMenu {
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The side whose menu is open.
    pub fn side(&self) -> Option<usize> {
        self.open.as_ref().map(|o| o.side)
    }

    /// Opens the menu of `side` under `anchor`. `current`: the plugin and
    /// path the side shows.
    pub fn open(&mut self, side: usize, anchor: Rect, current: (usize, String), keyboard: bool) {
        self.open = Some(Open { side, anchor, lit: None, current, keyboard, scroll: true, fresh: true });
        self.light_current();
    }

    pub fn close(&mut self) {
        self.open = None;
    }

    /// Plugin `plugin` (called `name`) is being asked for its places.
    pub fn loading(&mut self, plugin: usize, name: &str) {
        match self.groups.iter_mut().find(|g| g.plugin == plugin) {
            Some(g) => g.state = State::Loading,
            None => {
                self.groups.push(Group { plugin, name: name.to_owned(), icon: crate::tabs::RootIcon::Drive, path: None, places: Vec::new(), state: State::Loading });
                self.groups.sort_by_key(|g| g.plugin);
            }
        }
    }

    pub fn set_icon(&mut self, plugin: usize, icon: Option<&str>) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            group.icon = crate::tabs::RootIcon::from_name(icon);
        }
    }

    /// Its places (each answer replaces the last).
    pub fn set(&mut self, plugin: usize, heading: String, path: Option<String>, places: Vec<Root>) {
        let lit_place = self.open.as_ref().and_then(|o| o.lit)
            .and_then(|row| match row {
                Row::Heading(g) => Some((self.groups.get(g)?.plugin, None)),
                Row::Place(g, p) => Some((self.groups.get(g)?.plugin, Some(self.groups.get(g)?.places.get(p)?.path.clone()))),
            });
        if let Some(g) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            if !heading.is_empty() {
                g.name = heading;
            }
            g.path = path;
            g.places = places;
        }
        // Keep the same place lit, or light the current one.
        let found = lit_place.and_then(|(plugin, path)| {
            self.groups.iter().enumerate().find_map(|(gi, group)| {
                if group.plugin != plugin { return None; }
                match &path {
                    None => group.path.as_ref().map(|_| Row::Heading(gi)),
                    Some(path) => group.places.iter().position(|r| r.path == *path).map(|pi| Row::Place(gi, pi)),
                }
            })
        });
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

    pub fn finished(&mut self, plugin: usize) {
        if let Some(g) = self.groups.iter_mut().find(|g| g.plugin == plugin) {
            g.state = State::Done;
        }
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
            self.groups.iter().position(|g| g.plugin == plugin && g.path.is_some()).map(Row::Heading)
        }).or_else(|| self.all().next());
        if let Some(o) = self.open.as_mut() {
            o.scroll |= o.lit != at;
            o.lit = at;
        }
    }

    /// Every selectable heading and place, in menu order.
    fn all(&self) -> impl Iterator<Item = Row> + '_ {
        self.groups.iter().enumerate().flat_map(|(gi, g)| {
            g.path.as_ref().map(|_| Row::Heading(gi)).into_iter()
                .chain((0..g.places.len()).map(move |pi| Row::Place(gi, pi)))
        })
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
        o.keyboard = true;
        o.scroll = true;
    }

    /// A letter typed: the places whose name starts with it (`c` for `C:`).
    /// One: chosen at once, as in Total Commander's Alt+F1; several: the
    /// next of them is lit.
    fn letter(&mut self, c: char) -> Option<Row> {
        let c = c.to_lowercase().next()?;
        let hits: Vec<Row> = self
            .all()
            .filter(|row| match *row {
                Row::Heading(g) => self.groups[g].name.to_lowercase().starts_with(c),
                Row::Place(g, p) => self.groups[g].places[p].name.to_lowercase().starts_with(c),
            })
            .collect();
        let o = self.open.as_mut()?;
        o.keyboard = true;
        match hits.len() {
            0 => None,
            1 => Some(hits[0]),
            _ => {
                let after = o.lit.and_then(|l| hits.iter().position(|&h| h == l)).map_or(0, |i| (i + 1) % hits.len());
                o.lit = Some(hits[after]);
                o.scroll = true;
                None
            }
        }
    }

    fn destination(&self, row: Row) -> Option<(usize, &str)> {
        let (g, path) = match row {
            Row::Heading(g) => (self.groups.get(g)?, self.groups.get(g)?.path.as_deref()?),
            Row::Place(g, p) => (self.groups.get(g)?, self.groups.get(g)?.places.get(p)?.path.as_str()),
        };
        Some((g.plugin, path))
    }

    fn go(&mut self, at: Row, new_tab: bool) -> Option<DriveAction> {
        let side = self.open.as_ref()?.side;
        let (plugin, path) = self.destination(at)?;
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
                "{} panel: drives and places",
                if o.side == 0 { "Left" } else { "Right" }
            )));
            // Leave the panel's cursor row, which holds the focus.
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }

        // Keys.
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
                actions.extend(self.go(at, ctrl_enter));
                return actions;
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
        let (anchor, keyboard, side) = (o.anchor, o.keyboard, o.side);
        let screen = ctx.viewport_rect();
        let max_height = (screen.bottom() - anchor.bottom() - 24.0).max(100.0);
        // Hangs from ▾ with its right edge under ▾'s, as in Windows Terminal.
        let x = (anchor.right() - WIDTH).min(screen.right() - WIDTH - 8.0).max(screen.left() + 8.0);
        let current = self.current_place();
        let mut chosen: Option<(Row, bool)> = None;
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
                        b.set_label(if side == 0 { "Left panel: drives and places" } else { "Right panel: drives and places" });
                    });
                    ui.scope_builder(egui::UiBuilder::new().accessibility_parent(menu_id), |ui| {
                      egui::ScrollArea::vertical().max_height(max_height).show(ui, |ui| {
                        if self.groups.is_empty() {
                            note(ui, theme, "No places to show");
                        }
                        for (gi, g) in self.groups.iter().enumerate() {
                            if gi > 0 {
                                ui.add_space(4.0);
                            }
                            let at = Row::Heading(gi);
                            let selected = lit == Some(at);
                            let resp = heading(ui, theme, &g.name, g.icon, g.state == State::Loading, selected, selected && keyboard, g.path.is_some());
                            if g.path.is_some() {
                                if resp.hovered() { hovered = Some(at); }
                                if selected && keyboard {
                                    resp.request_focus();
                                }
                                if selected && scroll { resp.scroll_to_me(None); }
                                let new_tab = resp.middle_clicked() || (resp.clicked() && ui.input(|i| i.modifiers.command));
                                if resp.clicked() || resp.middle_clicked() { chosen = Some((at, new_tab)); }
                            }
                            match &g.state {
                                State::Failed(msg) => note(ui, theme, &format!("Error: {msg}")),
                                State::Done if g.places.is_empty() => note(ui, theme, "Nothing here"),
                                _ => {}
                            }
                            for (pi, r) in g.places.iter().enumerate() {
                                let at = Row::Place(gi, pi);
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                                let lit = lit == Some(at);
                                if resp.hovered() {
                                    hovered = Some(at);
                                }
                                let elided = place_row(ui, theme, rect, r, lit || resp.hovered(), lit && keyboard, current == Some((gi, pi)));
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
                                let new_tab = resp.middle_clicked() || (resp.clicked() && ui.input(|i| i.modifiers.command));
                                if resp.clicked() || resp.middle_clicked() {
                                    chosen = Some((at, new_tab));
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
                    o.keyboard = false;
                }
            }
        }
        if let Some((at, new_tab)) = chosen {
            actions.extend(self.go(at, new_tab));
            return actions;
        }
        // A click outside closes it (not the one that opened it, on ▾).
        let outside = ctx.input(|i| {
            i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p) && !anchor.contains(p))
        });
        if outside && !fresh {
            self.close();
        }
        actions
    }
}

/// A group's heading: its root icon and the plugin's name for the group,
/// lined up with the icons and names of its places.
fn heading(ui: &mut egui::Ui, theme: &Theme, text: &str, icon: crate::tabs::RootIcon, loading: bool, lit: bool, focused: bool, selectable: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), HEADING_H), if selectable { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    if lit || (selectable && resp.hovered()) { p.rect_filled(rect, 6.0, theme.selection); }
    if focused {
        p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    crate::tabs::root_icon(p, pos2(rect.left() + 18.0, rect.center().y), theme.file_icon, icon);
    let x = rect.left() + 34.0;
    let right = rect.right() - if loading { 25.0 } else { 10.0 };
    let g = crate::panel::elide_end(ui, text, FontId::proportional(FONT), theme.muted, (right - x).max(0.0));
    let end = x + g.size().x;
    if g.elided {
        resp.clone().on_hover_text(text);
    }
    let clip = Rect::from_min_max(pos2(x, rect.top()), pos2(right.max(x), rect.bottom()));
    p.with_clip_rect(clip).galley(pos2(x, rect.center().y - g.size().y / 2.0), g, theme.muted);
    if loading {
        crate::panel::spinner(p, pos2(end.min(right) + 12.0, rect.center().y), 4.5, theme.accent, ui.input(|i| i.time));
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(if selectable { accesskit::Role::MenuItem } else { accesskit::Role::Label });
        b.set_label(text);
        if selectable { b.add_action(accesskit::Action::Click); }
    });
    resp
}

fn note(ui: &mut egui::Ui, theme: &Theme, text: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
    let g = crate::panel::elide_end(ui, text, FontId::proportional(FONT), theme.faint, rect.width() - 20.0);
    ui.painter().galley(pos2(rect.left() + 10.0, rect.center().y - g.size().y / 2.0), g, theme.faint);
}

#[allow(clippy::too_many_arguments)]
fn place_row(ui: &egui::Ui, theme: &Theme, rect: Rect, r: &Root, lit: bool, focused: bool, current: bool) -> bool {
    let p = ui.painter();
    if lit {
        p.rect_filled(rect, 6.0, theme.selection);
    }
    if focused {
        p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    let c = pos2(rect.left() + 18.0, rect.center().y);
    // Each place is a folder to go into; the group's heading has the drive.
    crate::panel::folder_icon(p, c, theme.folder, theme.folder_edge);
    let name_x = rect.left() + 34.0;
    let right = if current {
        // The place the panel is in: a dot at the right.
        p.circle_filled(pos2(rect.right() - 12.0, rect.center().y), 3.0, theme.accent);
        rect.right() - 24.0
    } else {
        rect.right() - 10.0
    };
    let label_room = if r.label.as_ref().is_some_and(|label| !label.is_empty()) {
        let ellipsis = ui.fonts_mut(|f| f.layout_no_wrap("…".to_owned(), FontId::proportional(FONT), theme.muted));
        10.0 + ellipsis.size().x
    } else {
        0.0
    };
    let name_right = (right - label_room).max(name_x);
    let name = crate::panel::elide_end(ui, &r.name, FontId::proportional(FONT), theme.text, name_right - name_x);
    let mut elided = name.elided;
    let label_x = name_x + name.size().x + 10.0;
    let name_clip = Rect::from_min_max(pos2(name_x, rect.top()), pos2(name_right, rect.bottom()));
    p.with_clip_rect(name_clip).galley(pos2(name_x, rect.center().y - name.size().y / 2.0), name, theme.text);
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
    use xcmd_protocol::root;

    #[test]
    fn location_text_fits_and_reports_truncation() {
        let ctx = Context::default();
        let theme = Theme::light();
        for (name, label, current, expected_name, expected_label) in [
            ("C:", "System", true, false, false),
            ("C:", "A very long volume label that will not fit in the available space at all", false, false, true),
            ("a-very-long-bucket-name-that-continues-past-the-edge-of-the-menu-and-keeps-going", "Region", true, true, true),
        ] {
            let mut r = Root::new("/", name, root::DRIVE);
            r.label = Some(label.into());
            let mut truncated = false;
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(WIDTH - 12.0, ROW_H));
                truncated = place_row(ui, &theme, rect, &r, false, false, current);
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
        menu.open(0, Rect::from_min_size(pos2(300.0, 10.0), vec2(20.0, 20.0)), (1, "/bucket".into()), false);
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
        m.open(0, Rect::NOTHING, (0, current.into()), true);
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
        assert_eq!(lit_path(&m).as_deref(), Some("C:\\"), "else the first");
    }

    #[test]
    fn keys_move_and_letters_choose() {
        let mut m = menu(&[("C:\\", "C:"), ("D:\\", "D:"), ("E:\\", "E:")], "C:\\");
        m.step(1);
        assert_eq!(lit_path(&m).as_deref(), Some("D:\\"));
        m.step(-2);
        assert_eq!(lit_path(&m).as_deref(), Some("E:\\"), "wraps round");
        m.step(isize::MIN);
        assert_eq!(lit_path(&m).as_deref(), Some("C:\\"));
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
        assert_eq!(lit_path(&m).as_deref(), Some("ftp://example.org/"), "↓ goes on into the next group");
        m.failed(1, "offline".into());
        m.close();
        m.loading(0, "Local files");
        m.open(1, Rect::NOTHING, (0, "C:\\".into()), false);
        assert_eq!(lit_path(&m).as_deref(), Some("C:\\"), "shown at once, before the plugin answers again");
        assert_eq!(m.side(), Some(1));
    }

    #[test]
    fn keeps_the_selected_plugin_when_places_share_a_path() {
        let mut m = menu(&[("/", "Local")], "/");
        m.loading(1, "S3");
        m.set(1, "Buckets".into(), None, vec![Root::new("/", "S3 root", root::NETWORK)]);
        m.step(1);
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
        m.open(1, Rect::NOTHING, (3, "/".into()), true);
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
        m.open(0, Rect::from_min_size(pos2(300.0, 20.0), vec2(30.0, 30.0)), (0, String::new()), false);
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
        m.open(0, Rect::from_min_size(pos2(300.0, 20.0), vec2(30.0, 30.0)), (0, "/drive0".into()), true);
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
        m.open(0, Rect::from_min_size(pos2(300.0, 20.0), vec2(30.0, 30.0)), (0, "/drive0".into()), true);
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
                egui::Shape::Text(text) => text.galley.text() == "SFTP"
                    && shape.clip_rect.contains(text.pos + text.galley.size() / 2.0)
                    && text.pos.y < 400.0,
                _ => false,
            });
            output.drop_without_applying_deltas();
        }
        assert_eq!(m.open.as_ref().unwrap().lit, Some(Row::Heading(1)));
        assert!(visible, "Keyboard navigation must reveal the selected heading");
    }
}
