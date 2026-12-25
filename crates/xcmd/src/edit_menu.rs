//! The right-click menu of text fields: Cut, Copy, Paste, Select all.
//!
//! Every `TextEdit` in every window has it: [`finish`], at the end of a
//! window's frame, sees which one was right-clicked. The fields the app
//! draws itself (`panel::field_mouse`) ask for it with [`open`].
//!
//! The menu does what the keys do: what is chosen reaches the field as the
//! event Ctrl+X, C, V or A would have been. While it is open it takes the
//! keys, and the clicks on it, before anything else sees them, so the field
//! keeps the keyboard and its selection, and the list, dialog or palette it
//! is in stays open. A click anywhere else closes it and does its own job.
//! (An egui plugin takes them. It can't draw the menu too: in debug builds
//! egui calls the plugins for each widget under the pointer, and one that
//! is drawing would wait for itself.)

use eframe::egui::{self, Context, Event, Id, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Ui, ViewportCommand, ViewportId};
use egui::text::CCursorRange;
use egui::text_edit::TextEditState;

/// Passes of the main window a paste is waited for: with no text on the
/// clipboard none comes, and a later Ctrl+V must not be taken for it.
const PASTE_PASSES: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

const ITEMS: [(Item, &str); 4] = [(Item::Cut, "Cut"), (Item::Copy, "Copy"), (Item::Paste, "Paste"), (Item::SelectAll, "Select all")];

#[derive(Clone)]
struct Menu {
    viewport: ViewportId,
    pos: Pos2,
    /// The field it is for, and whether that is a `TextEdit` (or one the
    /// app draws itself).
    field: Id,
    text_edit: bool,
    /// Something is selected, and may be copied (not in a password).
    can_copy: bool,
    /// The item picked with the keyboard.
    picked: Option<usize>,
    /// A button went down on the menu.
    pressed: bool,
    /// Where it and its items were last drawn.
    area: Rect,
    rects: [Rect; ITEMS.len()],
}

impl Menu {
    fn enabled(&self, item: Item) -> bool {
        self.can_copy || !matches!(item, Item::Cut | Item::Copy)
    }

    /// The next item that can be chosen, down or up from the picked one.
    fn step(&self, down: bool) -> Option<usize> {
        let n = ITEMS.len();
        let from = self.picked.unwrap_or(if down { n - 1 } else { 0 });
        (1..=n).map(|k| if down { (from + k) % n } else { (from + n - k) % n }).find(|&k| self.enabled(ITEMS[k].0))
    }
}

/// A paste under way, for a field in `viewport`.
#[derive(Clone)]
struct Pasting {
    viewport: ViewportId,
    left: u8,
    text: Option<String>,
}

#[derive(Clone, Default)]
struct State {
    menu: Option<Menu>,
    /// Chosen by a screen reader: done as that window's next pass starts.
    chosen: Option<(ViewportId, Item)>,
    pasting: Option<Pasting>,
    /// The selection of the field with the keyboard, before a right press.
    before: Option<(Id, CCursorRange)>,
}

fn with<R>(ctx: &Context, f: impl FnOnce(&mut State) -> R) -> R {
    ctx.data_mut(|d| f(d.get_temp_mut_or_default(Id::unique("xcmd-edit-menu"))))
}

/// Gives the text fields drawn with `ctx` their menu.
pub fn install(ctx: &Context) {
    ctx.add_plugin(EditMenu);
}

/// Whether the menu is open in this window.
pub fn is_open(ctx: &Context) -> bool {
    let viewport = ctx.viewport_id();
    with(ctx, |s| s.menu.as_ref().is_some_and(|m| m.viewport == viewport))
}

/// Closes the menu if it is open in `viewport` (one just opened: a menu
/// left from the last window there).
pub fn close(ctx: &Context, viewport: ViewportId) {
    with(ctx, |s| s.menu.take_if(|m| m.viewport == viewport));
}

/// Opens the menu at the pointer, for the field `id` that the app draws
/// itself; `selected`: it has a selection.
pub fn open(ctx: &Context, id: Id, selected: bool) {
    open_at_pointer(ctx, id, false, selected);
}

/// Opens the menu for the `TextEdit` `id`, for a right-click beside its
/// text but in its box.
pub fn open_for(ctx: &Context, id: Id) {
    let selected = TextEditState::load(ctx, id).and_then(|s| s.cursor.char_range()).is_some_and(|r| !r.is_empty());
    ctx.memory_mut(|m| m.request_focus(id));
    let secret = ctx.data(|d| d.get_temp::<bool>(secret_id(id))).unwrap_or(false);
    open_at_pointer(ctx, id, true, selected && !secret);
}

/// Says whether the `TextEdit` `id` shows a password: nothing is cut or
/// copied from one.
pub fn set_secret(ctx: &Context, id: Id, secret: bool) {
    ctx.data_mut(|d| d.insert_temp(secret_id(id), secret));
}

fn secret_id(id: Id) -> Id {
    id.with("xcmd-secret")
}

fn open_at_pointer(ctx: &Context, field: Id, text_edit: bool, can_copy: bool) {
    let Some(pos) = ctx.pointer_interact_pos() else { return };
    let viewport = ctx.viewport_id();
    let menu = Menu { viewport, pos, field, text_edit, can_copy, picked: None, pressed: false, area: Rect::NOTHING, rects: [Rect::NOTHING; ITEMS.len()] };
    with(ctx, |s| s.menu = Some(menu));
    ctx.request_repaint();
}

struct EditMenu;

impl egui::Plugin for EditMenu {
    fn debug_name(&self) -> &'static str {
        "xcmd edit menu"
    }

    fn input_hook(&mut self, ctx: &Context, input: &mut RawInput) {
        let viewport = input.viewport_id;
        let mut state = with(ctx, |s| s.clone());
        let mut chosen = state.chosen.take_if(|(v, _)| *v == viewport).map(|(_, item)| item);
        if let Some(mut menu) = state.menu.take_if(|m| m.viewport == viewport) {
            let (open, item) = menu_input(&mut menu, input);
            chosen = chosen.or(item);
            state.menu = open.then_some(menu);
        }
        take_paste(ctx, &mut state, input);
        match chosen {
            Some(Item::Cut) => input.events.push(Event::Cut),
            Some(Item::Copy) => input.events.push(Event::Copy),
            Some(Item::SelectAll) => {
                let mac = cfg!(target_os = "macos");
                let modifiers = Modifiers { ctrl: !mac, mac_cmd: mac, command: true, ..Modifiers::NONE };
                input.events.extend([true, false].map(|pressed| Event::Key { key: Key::A, physical_key: None, pressed, repeat: false, modifiers }));
            }
            // Asked of the main window whichever window it is for: eframe
            // doesn't answer this for the dialogs' windows (immediate
            // viewports). The text comes in the main window's input.
            Some(Item::Paste) => {
                state.pasting = Some(Pasting { viewport, left: PASTE_PASSES, text: None });
                ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::RequestPaste);
            }
            None => {}
        }
        with(ctx, |s| *s = state);
    }

    fn on_begin_pass(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx();
        if !ctx.input(|i| i.pointer.button_pressed(PointerButton::Secondary)) {
            return;
        }
        let before = ctx.memory(|m| m.focused()).and_then(|id| {
            let range = TextEditState::load(ctx, id)?.cursor.char_range()?;
            (!range.is_empty()).then_some((id, range))
        });
        with(ctx, |s| s.before = before);
    }
}

/// Opens the menu if a `TextEdit` was right-clicked, and draws it if it is
/// open: at the end of a window's frame.
pub fn finish(ctx: &Context) {
    let is_field = |id: Id| TextEditState::load(ctx, id).is_some();
    if ctx.input(|i| i.pointer.button_pressed(PointerButton::Secondary)) {
        // egui puts the caret at any press, and selects with any button
        // held: a right-click in the selection keeps it.
        if ctx.interaction_snapshot(|s| s.contains_pointer.clone()).into_iter().any(is_field) {
            ctx.stop_dragging();
        }
        if let Some((id, range)) = with(ctx, |s| s.before.take()) {
            keep_selection(ctx, id, range);
        }
    }
    let (clicked, touched) = ctx.interaction_snapshot(|s| (s.clicked, s.long_touched));
    let clicked = clicked.filter(|_| ctx.input(|i| i.pointer.secondary_clicked()));
    if let Some(id) = clicked.or(touched).filter(|&id| is_field(id)) {
        open_for(ctx, id);
    }
    show(ctx);
}

/// After a right press in the field `id`, whose selection was `range`: back
/// to it if the press was in it.
fn keep_selection(ctx: &Context, id: Id, range: CCursorRange) {
    let Some(mut state) = TextEditState::load(ctx, id) else { return };
    let Some(now) = state.cursor.char_range().filter(|r| r.is_empty()) else { return };
    let [from, to] = range.sorted_cursors();
    if ctx.memory(|m| m.has_focus(id)) && from.index <= now.primary.index && now.primary.index <= to.index {
        state.cursor.set_char_range(Some(range));
        state.store(ctx, id);
        // Drawn again, so the selection doesn't flicker.
        ctx.request_discard("a right-click keeps the selection");
    }
}

/// What the open menu takes from `input`. Whether it stays open, and the
/// item chosen.
fn menu_input(menu: &mut Menu, input: &mut RawInput) -> (bool, Option<Item>) {
    if !input.focused {
        return (false, None);
    }
    let (mut open, mut chosen) = (true, None);
    input.events.retain(|event| {
        if !open {
            // (What comes with a key already used, its text, goes too.)
            return chosen.is_none() || !matches!(event, Event::Text(_));
        }
        match event {
            Event::Key { key, pressed: true, .. } => {
                match key {
                    Key::ArrowDown => menu.picked = menu.step(true),
                    Key::ArrowUp => menu.picked = menu.step(false),
                    Key::Enter | Key::Space => {
                        if let Some(k) = menu.picked {
                            chosen = Some(ITEMS[k].0);
                            open = false;
                        }
                    }
                    Key::Escape => open = false,
                    _ => {}
                }
                false
            }
            Event::Text(_) | Event::Ime(_) | Event::Copy | Event::Cut | Event::Paste(_) | Event::PasteImage(_) | Event::MouseWheel { .. } => false,
            Event::PointerMoved(_) => {
                menu.picked = None;
                true
            }
            Event::PointerButton { pos, pressed: true, .. } => {
                menu.pressed = menu.area.contains(*pos);
                open = menu.pressed;
                !menu.pressed
            }
            Event::PointerButton { pos, pressed: false, .. } if menu.pressed => {
                menu.pressed = false;
                let item = menu.rects.iter().position(|r| r.contains(*pos)).map(|k| ITEMS[k].0);
                if let Some(item) = item.filter(|&item| menu.enabled(item)) {
                    chosen = Some(item);
                    open = false;
                }
                false
            }
            _ => true,
        }
    });
    (open, chosen)
}

/// Takes the text of a paste under way from the main window's input to
/// that of the window it is for.
fn take_paste(ctx: &Context, state: &mut State, input: &mut RawInput) {
    let Some(pasting) = &mut state.pasting else { return };
    if input.viewport_id == ViewportId::ROOT && pasting.text.is_none() {
        input.events.retain(|event| match event {
            Event::Paste(text) => {
                pasting.text = Some(text.clone());
                false
            }
            // A picture: not for a text field.
            Event::PasteImage(_) => false,
            _ => true,
        });
        pasting.left -= 1;
    }
    if input.viewport_id == pasting.viewport {
        if let Some(text) = pasting.text.take() {
            input.events.push(Event::Paste(text));
            state.pasting = None;
            return;
        }
    }
    if pasting.left == 0 {
        state.pasting = None;
    } else {
        // eframe adds the text to the input without asking for a frame.
        ctx.request_repaint_of(ViewportId::ROOT);
    }
}

/// Draws the menu, if it is open in this window.
fn show(ctx: &Context) {
    let viewport = ctx.viewport_id();
    let Some(menu) = with(ctx, |s| s.menu.clone()).filter(|m| m.viewport == viewport) else { return };
    if ctx.read_response(menu.field).is_none() {
        return close(ctx, viewport); // the field is gone
    }
    let mut rects = menu.rects;
    let mut clicked = None;
    let shown = egui::Popup::new(Id::unique("xcmd-edit-menu-popup"), ctx.clone(), menu.pos, egui::LayerId::background())
        .kind(egui::PopupKind::Menu)
        .layout(egui::Layout::top_down_justified(egui::Align::Min))
        .style(egui::containers::menu::menu_style)
        .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
        .gap(0.0)
        .show(|ui| {
            ui.set_min_width(120.0);
            for (k, (item, label)) in ITEMS.into_iter().enumerate() {
                if item == Item::SelectAll {
                    ui.separator();
                }
                let resp = ui.add_enabled(menu.enabled(item), egui::Button::selectable(menu.picked == Some(k), label));
                rects[k] = resp.rect;
                // Only a screen reader's: the mouse's never get here.
                if resp.clicked() {
                    clicked = Some(item);
                }
            }
        });
    let Some(shown) = shown else { return };
    if menu.area == Rect::NOTHING {
        ctx.move_to_top(shown.response.layer_id); // over the popup its field is in
    }
    if clicked.is_some() {
        if menu.text_edit {
            ctx.memory_mut(|m| m.request_focus(menu.field));
        }
        ctx.request_repaint();
    }
    with(ctx, |s| match clicked {
        Some(item) => (s.menu, s.chosen) = (None, Some((viewport, item))),
        None => {
            if let Some(m) = &mut s.menu {
                (m.area, m.rects) = (shown.response.rect, rects);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    struct Test {
        ctx: Context,
        text: String,
        secret: bool,
        time: f64,
    }

    const FIELD: &str = "test-field";

    impl Test {
        fn new(text: &str) -> Self {
            let ctx = Context::default();
            install(&ctx);
            let mut t = Test { ctx, text: text.to_owned(), secret: false, time: 0.0 };
            t.step(vec![]);
            t.ctx.memory_mut(|m| m.request_focus(Id::unique(FIELD)));
            t.step(vec![]);
            t
        }

        fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
            self.time += 0.1;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))), time: Some(self.time), events, ..Default::default() };
            let (text, secret) = (&mut self.text, self.secret);
            self.ctx.clone().run_ui(input, |ui| {
                let id = Id::unique(FIELD);
                set_secret(ui.ctx(), id, secret);
                ui.put(Rect::from_min_size(pos2(10.0, 10.0), vec2(200.0, 20.0)), egui::TextEdit::singleline(text).id(id).password(secret));
                finish(ui.ctx());
            })
        }

        /// A frame; what it copied, and whether it asked for the clipboard.
        fn step(&mut self, events: Vec<Event>) -> (Option<String>, bool) {
            let output = self.frame(events);
            let copied = output.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            });
            let asked = output.viewport_output.values().any(|v| v.commands.contains(&ViewportCommand::RequestPaste));
            output.drop_without_applying_deltas();
            (copied, asked)
        }

        fn click(&mut self, pos: Pos2, button: PointerButton) -> (Option<String>, bool) {
            let event = |pressed| Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE };
            self.step(vec![Event::PointerMoved(pos)]);
            self.step(vec![event(true)]);
            let result = self.step(vec![event(false)]);
            self.step(vec![]);
            result
        }

        fn choose(&mut self, item: Item) -> (Option<String>, bool) {
            let k = ITEMS.iter().position(|(i, _)| *i == item).unwrap();
            let pos = with(&self.ctx, |s| s.menu.as_ref().expect("the menu").rects[k].center());
            self.click(pos, PointerButton::Primary)
        }

        fn select(&mut self, from: usize, to: usize) {
            let id = Id::unique(FIELD);
            let mut state = TextEditState::load(&self.ctx, id).unwrap();
            state.cursor.set_char_range(Some(CCursorRange::two(egui::text::CCursor::new(from), egui::text::CCursor::new(to))));
            state.store(&self.ctx, id);
            self.step(vec![]);
        }

        fn selection(&self) -> (usize, usize) {
            let range = TextEditState::load(&self.ctx, Id::unique(FIELD)).unwrap().cursor.char_range().unwrap();
            let [a, b] = range.sorted_cursors();
            (a.index.into(), b.index.into())
        }

        fn focused(&self) -> bool {
            self.ctx.memory(|m| m.has_focus(Id::unique(FIELD)))
        }
    }

    /// In the text; past its end.
    const IN: Pos2 = pos2(20.0, 20.0);
    const PAST: Pos2 = pos2(190.0, 20.0);

    fn key(key: Key) -> Event {
        Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    #[test]
    fn a_right_click_in_the_selection_keeps_it_and_copies_or_cuts_it() {
        let mut t = Test::new("hello world");
        t.select(0, 5);
        t.click(IN, PointerButton::Secondary);
        assert!(is_open(&t.ctx));
        assert_eq!(t.selection(), (0, 5));
        assert_eq!(t.choose(Item::Copy).0.as_deref(), Some("hello"));
        assert!(!is_open(&t.ctx) && t.focused());
        assert_eq!(t.selection(), (0, 5));
        t.click(IN, PointerButton::Secondary);
        assert_eq!(t.choose(Item::Cut).0.as_deref(), Some("hello"));
        assert_eq!(t.text, " world");
    }

    #[test]
    fn a_right_click_beside_the_selection_moves_the_caret_there() {
        let mut t = Test::new("hello world");
        t.select(0, 5);
        t.click(PAST, PointerButton::Secondary);
        assert_eq!(t.selection(), (11, 11));
        // Nothing to copy: the item does nothing, and the menu stays.
        assert_eq!(t.choose(Item::Copy).0, None);
        assert!(is_open(&t.ctx));
        t.choose(Item::SelectAll);
        assert_eq!(t.selection(), (0, 11));
    }

    #[test]
    fn paste_asks_for_the_clipboard_and_goes_into_the_field() {
        let mut t = Test::new("hello");
        t.click(PAST, PointerButton::Secondary);
        assert!(t.choose(Item::Paste).1, "asked of eframe");
        t.step(vec![Event::Paste(" there".into())]);
        assert_eq!(t.text, "hello there");
        assert!(with(&t.ctx, |s| s.pasting.is_none()));
        // Nothing on the clipboard: not waited for forever.
        t.click(PAST, PointerButton::Secondary);
        t.choose(Item::Paste);
        for _ in 0..PASTE_PASSES {
            t.step(vec![]);
        }
        assert!(with(&t.ctx, |s| s.pasting.is_none()));
    }

    #[test]
    fn a_paste_for_a_dialogs_window_leaves_the_main_windows_input() {
        let ctx = Context::default();
        let dialog = ViewportId::from_hash_of("dialog");
        let mut state = State { pasting: Some(Pasting { viewport: dialog, left: PASTE_PASSES, text: None }), ..Default::default() };
        let mut main = RawInput { events: vec![Event::Paste("x".into())], ..Default::default() };
        take_paste(&ctx, &mut state, &mut main);
        assert!(main.events.is_empty());
        let mut input = RawInput { viewport_id: dialog, ..Default::default() };
        take_paste(&ctx, &mut state, &mut input);
        assert_eq!(input.events, [Event::Paste("x".into())]);
        assert!(state.pasting.is_none());
    }

    #[test]
    fn nothing_is_copied_from_a_password() {
        let mut t = Test::new("secret");
        t.secret = true;
        t.select(0, 6);
        t.click(IN, PointerButton::Secondary);
        assert_eq!(t.choose(Item::Cut).0, None);
        assert_eq!(t.text, "secret");
        assert!(is_open(&t.ctx));
    }

    #[test]
    fn the_menu_has_the_keyboard_while_it_is_open() {
        let mut t = Test::new("hello");
        t.click(PAST, PointerButton::Secondary);
        t.step(vec![key(Key::X), Event::Text("x".into())]);
        assert_eq!(t.text, "hello");
        t.step(vec![key(Key::Escape)]);
        assert!(!is_open(&t.ctx) && t.focused(), "Esc closes only the menu");
        // ↑ goes to the last item, ↓ on to the first that can be chosen.
        t.click(PAST, PointerButton::Secondary);
        t.step(vec![key(Key::ArrowUp)]);
        t.step(vec![key(Key::Enter)]);
        assert_eq!(t.selection(), (0, 5));
        t.select(5, 5);
        t.click(PAST, PointerButton::Secondary);
        t.step(vec![key(Key::ArrowDown)]);
        assert!(t.step(vec![key(Key::Space), Event::Text(" ".into())]).1, "Paste");
        assert_eq!(t.text, "hello");
    }

    #[test]
    fn a_click_elsewhere_closes_the_menu() {
        let mut t = Test::new("hello");
        t.click(PAST, PointerButton::Secondary);
        t.click(pos2(390.0, 290.0), PointerButton::Primary);
        assert!(!is_open(&t.ctx));
    }
}
