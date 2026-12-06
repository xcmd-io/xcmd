//! The bookmark form: Add bookmark… (Ctrl+Shift+D, F7 in the Bookmarks
//! location, the drive menu) and Edit bookmark (F2 in Bookmarks). Its name,
//! the plugin it is in, and the folder.

use eframe::egui::{self, pos2, text::CCursor, text::CCursorRange, vec2, Align2, FontId, Id, Key, Modifiers, Sense, Ui};

use crate::dialog::{alt_key, caption, footer, keyed_caption, pick_keys, Button};
use crate::theme::Theme;

/// A plugin the form offers: its number, its name as the drive menu shows
/// it, and its id (as bookmarks keep it).
pub struct PluginChoice {
    pub plugin: usize,
    pub label: String,
    pub key: String,
    /// Its icon, as its node in the drive menu has it.
    pub icon: crate::tabs::RootIcon,
}

/// What the form holds when it is accepted.
pub struct BookmarkFields {
    pub name: String,
    /// The plugin's id.
    pub plugin: String,
    pub path: String,
}

pub enum FormOutcome {
    /// Enter or the action button, with what was filled in (it passed the check).
    Submit(BookmarkFields),
    /// Escape, Cancel or the window's close button.
    Cancel,
}

pub struct BookmarkForm {
    /// Which bookmark it edits (by index); None: a new one.
    pub editing: Option<usize>,
    pub name: String,
    pub path: String,
    /// The plugin chosen: a number of one of `plugins`.
    pub plugin: usize,
    plugins: Vec<PluginChoice>,
    /// The name follows the folder (its last part) until it is typed in.
    name_follows: bool,
    /// The field to give the keyboard next frame (0 name, 1 folder), and
    /// the text to select in it.
    focus: Option<(usize, Option<(usize, usize)>)>,
    /// A field or the dropdown had the keyboard last frame.
    pub has_focus: bool,
    /// One of the buttons (or the dropdown) had it: Enter is theirs.
    button_focus: bool,
}

/// Height of a field (and of the Plugin dropdown, to line up with them).
const FIELD_H: f32 = 36.0;

impl BookmarkForm {
    /// A new bookmark of `path` in plugin `plugin`: named after the folder
    /// (until the name is typed), the folder field focused and selected.
    pub fn add(plugins: Vec<PluginChoice>, plugin: usize, path: String) -> Self {
        let n = path.chars().count();
        BookmarkForm {
            editing: None,
            name: crate::settings::default_bookmark_name(&path),
            path,
            plugin,
            plugins,
            name_follows: true,
            focus: Some((1, Some((0, n)))),
            has_focus: false,
            button_focus: false,
        }
    }

    /// Bookmark number `i` as it is: the name field focused and selected.
    pub fn edit(plugins: Vec<PluginChoice>, i: usize, name: String, plugin: usize, path: String) -> Self {
        let n = name.chars().count();
        BookmarkForm {
            editing: Some(i),
            name,
            path,
            plugin,
            plugins,
            name_follows: false,
            focus: Some((0, Some((0, n)))),
            has_focus: false,
            button_focus: false,
        }
    }

    pub fn title(&self) -> &'static str {
        if self.editing.is_some() { "Edit bookmark" } else { "Add bookmark" }
    }

    /// The chosen plugin's id.
    pub fn plugin_key(&self) -> String {
        self.plugins.iter().find(|p| p.plugin == self.plugin).map(|p| p.key.clone()).unwrap_or_default()
    }

    /// Gives the first field the keyboard (the same command again while it is open).
    pub fn focus_field(&mut self) {
        self.focus = Some((if self.editing.is_some() { 0 } else { 1 }, None));
    }

    /// Draws the form. `check` is given (name, plugin id, folder) and says
    /// what's wrong, which is shown under the fields; Enter and the action
    /// are refused while there is something.
    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool, check: impl Fn(&str, &str, &str) -> Result<(), String>) -> Option<FormOutcome> {
        let ctx = ui.ctx().clone();
        let ours = self.has_focus || self.button_focus;
        if (own_window || ours) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            return Some(FormOutcome::Cancel);
        }
        let key = self.plugin_key();
        let valid = check(self.name.trim(), &key, self.path.trim());
        // Enter in a field (or, in a window of its own, with nothing else
        // focused) is the action; the dropdown and the buttons keep it.
        let enter_is_ours = (self.has_focus && !self.button_focus) || (own_window && !self.button_focus && !self.has_focus);
        if enter_is_ours && valid.is_ok() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            return Some(FormOutcome::Submit(self.fields()));
        }
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        let keys = pick_keys(&["Name", "Plugin", "Folder"], &[]);
        let take = |ui: &Ui, k: Option<char>| k.is_some_and(|k| alt_key(ui, k, own_window || ours));

        // Name.
        if take(ui, keys[0]) {
            self.focus = Some((0, None));
        }
        labeled(ui, theme, "Name", keys[0]);
        let id = Id::unique("xcmd-bookmark-name").with(self.editing);
        let (name, name_changed) = self.field(ui, theme, id, 0, FieldOf::Name);
        if name_changed {
            self.name_follows = false;
        }
        ui.add_space(12.0);

        // Plugin.
        let pick_plugin = take(ui, keys[1]);
        labeled(ui, theme, "Plugin", keys[1]);
        let options: Vec<(usize, &str)> = self.plugins.iter().map(|p| (p.plugin, p.label.as_str())).collect();
        // The chosen plugin's icon inside the box, as in the drive menu.
        let plugins = &self.plugins;
        let icon_of = |plugin: usize| {
            plugins.iter().find(|p| p.plugin == plugin).map_or(crate::tabs::RootIcon::Drive, |p| p.icon)
        };
        let mut plugin = self.plugin;
        let width = ui.available_width();
        let id = Id::unique("xcmd-bookmark-plugin").with(self.editing);
        let dropdown = crate::find_dlg::icon_dropdown(ui, theme, id, &mut plugin, &options, &icon_of, width, FIELD_H);
        self.plugin = plugin;
        if pick_plugin {
            dropdown.request_focus();
        }
        ui.add_space(12.0);

        // Folder.
        if take(ui, keys[2]) {
            self.focus = Some((1, None));
        }
        labeled(ui, theme, "Folder", keys[2]);
        let id = Id::unique("xcmd-bookmark-path").with(self.editing);
        let (path, path_changed) = self.field(ui, theme, id, 1, FieldOf::Path);
        if path_changed && self.name_follows {
            self.name = crate::settings::default_bookmark_name(self.path.trim());
        }

        // What's wrong, on one line (always reserved, so nothing jumps).
        ui.add_space(8.0);
        let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
        let touched = !self.name.is_empty() || !self.path.is_empty();
        if let (Err(msg), true) = (&valid, touched) {
            let painter = ui.painter();
            let c = pos2(line.left() + 7.0, line.center().y);
            painter.circle_filled(c, 7.0, theme.error);
            painter.text(c, Align2::CENTER_CENTER, "!", FontId::proportional(11.0), theme.raised);
            let galley = ui.fonts_mut(|f| f.layout(msg.clone(), FontId::proportional(12.5), theme.error, line.width() - 20.0));
            painter.galley(pos2(line.left() + 20.0, line.center().y - 8.0), galley, theme.error);
            ctx.accesskit_node_builder(Id::unique("xcmd-bookmark-status").with(self.editing), |b| {
                b.set_role(egui::accesskit::Role::Status);
                b.set_live(egui::accesskit::Live::Polite);
                b.set_label(msg.clone());
            });
        }
        ui.add_space(14.0);

        let action = if self.editing.is_some() { "Save" } else { "Add" };
        let buttons = footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::primary(action).enabled(valid.is_ok())]);
        self.button_focus = buttons.iter().any(|b| b.has_focus()) || dropdown.has_focus();
        self.has_focus = name || path || dropdown.has_focus();
        if buttons[0].clicked() {
            Some(FormOutcome::Cancel)
        } else if buttons[1].clicked() {
            Some(FormOutcome::Submit(self.fields()))
        } else {
            None
        }
    }

    fn fields(&self) -> BookmarkFields {
        BookmarkFields { name: self.name.trim().to_owned(), plugin: self.plugin_key(), path: self.path.trim().to_owned() }
    }

    /// A text field `n` (0 name, 1 folder) in the dialogs' frame: the
    /// accent border shows the focus. Returns whether it has the keyboard,
    /// and whether it changed.
    fn field(&mut self, ui: &mut Ui, theme: &Theme, id: Id, n: usize, of: FieldOf) -> (bool, bool) {
        let ctx = ui.ctx().clone();
        let focused = ctx.memory(|m| m.has_focus(id));
        let mut out = None;
        crate::dialog::field_box(ui, theme, focused, |ui| {
                // The box's margins and border take 16 of its height.
                ui.set_min_height(FIELD_H - 16.0);
                let text = match of {
                    FieldOf::Name => &mut self.name,
                    FieldOf::Path => &mut self.path,
                };
                let o = egui::TextEdit::singleline(text)
                    .id(id)
                    .font(FontId::proportional(15.0))
                    .text_color(theme.text)
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY)
                    .show(ui);
                out = Some(o);
            });
        let o = out.expect("box contents always run");
        if let Some((want, select)) = self.focus {
            if want == n {
                o.response.request_focus();
                if let Some((a, b)) = select {
                    let mut state = o.state.clone();
                    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
                    state.store(&ctx, o.response.id);
                    ctx.request_repaint();
                }
                self.focus = None;
            }
        }
        let label = match of {
            FieldOf::Name => "Name",
            FieldOf::Path => "Folder",
        };
        ctx.accesskit_node_builder(o.response.id, |b| b.set_label(label));
        (o.response.has_focus(), o.response.changed())
    }
}

#[derive(Clone, Copy)]
enum FieldOf {
    Name,
    Path,
}

/// A field's caption, with its Alt letter underlined if it has one.
fn labeled(ui: &mut Ui, theme: &Theme, text: &str, key: Option<char>) {
    match key {
        Some(k) => keyed_caption(ui, theme, text, k),
        None => caption(ui, theme, text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugins() -> Vec<PluginChoice> {
        vec![
            PluginChoice { plugin: 0, label: "Local files".into(), key: "local".into(), icon: crate::tabs::RootIcon::Drive },
            PluginChoice { plugin: 3, label: "SFTP".into(), key: "sftp".into(), icon: crate::tabs::RootIcon::Terminal },
        ]
    }

    #[test]
    fn a_new_bookmark_is_named_after_its_folder() {
        let f = BookmarkForm::add(plugins(), 3, "/server/home/me".into());
        assert_eq!(f.name, "me");
        assert_eq!(f.plugin_key(), "sftp");
        assert_eq!(f.title(), "Add bookmark");
        let f = BookmarkForm::edit(plugins(), 2, "Work".into(), 0, "C:\\Work".into());
        assert_eq!((f.title(), f.plugin_key().as_str(), f.editing), ("Edit bookmark", "local", Some(2)));
    }
}
