//! Middle-button autoscroll for everything that scrolls but has none of its
//! own (the panels, the text viewer and file comparison do): dialogs, menus,
//! lists, settings, the terminal's scrollback, a zoomed-in image.
//!
//! As in the panels: hold the middle button and move the mouse to scroll,
//! faster the further from where it was pressed; or middle-click and it
//! keeps scrolling with the pointer until the next click, key or wheel turn
//! (that click does nothing else, and Esc only stops it).
//!
//! One autoscroll at a time, kept in the context: a scroller asks for its
//! share each frame with [`delta`] (or shows an egui `ScrollArea` through
//! [`Area`]), and the app calls [`finish`] after everything is drawn and
//! [`filter_input`] before each frame.

use eframe::egui::{self,
    containers::scroll_area::ScrollAreaOutput, CursorIcon, Event, Id, Key, LayerId, Order, PointerButton, Pos2, RawInput, Rect, ScrollArea, Ui,
    Vec2, Vec2b,
};

use crate::theme::Theme;

/// Moving this far from where the button went down makes a press a drag (as
/// in the panels).
const DRAG: f32 = 6.0;
/// No scrolling while the pointer is this close to where it started.
const DEAD: f32 = 10.0;
/// A press held longer than this, even without moving, stops on release
/// instead of staying on.
const HOLD: f64 = 0.4;

#[derive(Clone, Copy, Debug)]
struct Active {
    /// The scroller it was started over.
    target: Id,
    origin: Pos2,
    /// When the button went down (`InputState::time`).
    since: f64,
    /// Clicked: the button is up, it runs until the next input.
    sticky: bool,
    /// Held and moved past `DRAG`.
    dragged: bool,
    /// Directions the target can scroll in.
    axes: Vec2b,
    /// The pass in which the target last asked for its share.
    seen: u64,
}

impl Active {
    fn scrolling(&self) -> bool {
        self.sticky || self.dragged
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct State {
    active: Option<Active>,
    /// The release of the click that stopped a sticky autoscroll is not
    /// passed on either.
    swallow: bool,
}

fn key() -> Id {
    Id::unique("xcmd-autoscroll")
}

fn load(ctx: &egui::Context) -> State {
    ctx.data(|d| d.get_temp(key())).unwrap_or_default()
}

fn store(ctx: &egui::Context, s: State) {
    ctx.data_mut(|d| d.insert_temp(key(), s));
}

/// Whether some scroller is autoscrolling now.
#[cfg(test)]
pub(crate) fn active(ctx: &egui::Context) -> bool {
    load(ctx).active.is_some_and(|a| a.scrolling())
}

/// Points a second: slow and precise near the origin, fast further away
/// (the panels' speed).
fn speed(d: f32) -> f32 {
    let excess = (d.abs() - DEAD).max(0.0);
    (excess * 6.0 + excess * excess * 0.08).min(20_000.0).copysign(d)
}

/// The scroller `target`, shown in `rect` and able to scroll along `axes`:
/// starts autoscroll when the middle button goes down over it, and returns
/// how far to scroll it this frame (positive: further down / right).
pub(crate) fn delta(ui: &Ui, target: Id, rect: Rect, axes: Vec2b) -> Vec2 {
    let ctx = ui.ctx();
    let mut s = load(ctx);
    let pass = ctx.cumulative_pass_nr();
    match &mut s.active {
        Some(a) if a.target == target => {
            a.seen = pass;
            a.axes = axes;
        }
        Some(_) => return Vec2::ZERO,
        None => {
            let (pressed, pos, time) =
                ui.input(|i| (i.pointer.button_pressed(PointerButton::Middle), i.pointer.press_origin(), i.time));
            let Some(p) = pos.filter(|p| pressed && axes.any() && rect.contains(*p) && ui.rect_contains_pointer(rect)) else {
                return Vec2::ZERO;
            };
            s.active = Some(Active { target, origin: p, since: time, sticky: false, dragged: false, axes, seen: pass });
            store(ctx, s);
            return Vec2::ZERO;
        }
    }
    store(ctx, s);
    let a = s.active.unwrap();
    if !a.scrolling() {
        return Vec2::ZERO;
    }
    let (pos, dt) = ui.input(|i| (i.pointer.latest_pos(), i.stable_dt.min(0.1)));
    let Some(p) = pos else { return Vec2::ZERO };
    let d = p - a.origin;
    let v = Vec2::new(if axes.x { speed(d.x) } else { 0.0 }, if axes.y { speed(d.y) } else { 0.0 });
    v * dt
}

/// Shows an egui `ScrollArea` that can autoscroll.
pub(crate) trait Area {
    fn show_autoscroll<R>(self, ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> ScrollAreaOutput<R>;
    fn show_rows_autoscroll<R>(
        self,
        ui: &mut Ui,
        row_height: f32,
        rows: usize,
        add: impl FnOnce(&mut Ui, std::ops::Range<usize>) -> R,
    ) -> ScrollAreaOutput<R>;
}

impl Area for ScrollArea {
    fn show_autoscroll<R>(self, ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> ScrollAreaOutput<R> {
        let key = ui.next_auto_id();
        let out = self.show(ui, |ui| {
            let r = add(ui);
            scroll_inside(ui, key);
            r
        });
        after(ui, &out, key);
        out
    }

    fn show_rows_autoscroll<R>(
        self,
        ui: &mut Ui,
        row_height: f32,
        rows: usize,
        add: impl FnOnce(&mut Ui, std::ops::Range<usize>) -> R,
    ) -> ScrollAreaOutput<R> {
        let key = ui.next_auto_id();
        let out = self.show_rows(ui, row_height, rows, |ui, range| {
            let r = add(ui, range);
            scroll_inside(ui, key);
            r
        });
        after(ui, &out, key);
        out
    }
}

/// At the end of a scroll area's contents (nested areas have taken their
/// share by then): scrolls it if it is the one autoscrolling. An area is
/// known by where it is among its parent's widgets (enough for something
/// that lasts while the mouse is busy with it; if what's before it
/// changes, autoscroll just stops).
fn scroll_inside(ui: &Ui, key: Id) {
    let s = load(ui.ctx());
    if let Some(a) = s.active.filter(|a| a.target == key && a.scrolling()) {
        let d = delta(ui, key, Rect::NOTHING, a.axes);
        if d != Vec2::ZERO {
            ui.scroll_with_delta_animation(-d, egui::style::ScrollAnimation::none());
        }
    }
}

/// After a scroll area: it can be autoscrolled where its content doesn't fit.
fn after<R>(ui: &Ui, out: &ScrollAreaOutput<R>, key: Id) {
    let size = out.inner_rect.size();
    let axes = Vec2b::new(out.content_size.x > size.x + 0.5, out.content_size.y > size.y + 0.5);
    // Starts it (or keeps it alive); the scrolling itself is done inside.
    let _ = delta(ui, key, out.inner_rect, axes);
}

/// Before a frame: the click (or Esc) that stops a sticky autoscroll stops
/// it only, so it doesn't also press a button or close a dialog.
pub(crate) fn filter_input(ctx: &egui::Context, raw: &mut RawInput) {
    let mut s = load(ctx);
    if s.active.is_none() && !s.swallow {
        return;
    }
    let before = (s.active.is_some(), s.swallow);
    raw.events.retain(|e| match e {
        Event::PointerButton { pressed: true, .. } if s.active.is_some_and(|a| a.sticky) => {
            s.active = None;
            s.swallow = true;
            false
        }
        Event::PointerButton { pressed: false, .. } if s.swallow => {
            s.swallow = false;
            false
        }
        Event::Key { key: Key::Escape, pressed: true, .. } if s.active.is_some_and(|a| a.scrolling()) => {
            s.active = None;
            false
        }
        _ => true,
    });
    if (s.active.is_some(), s.swallow) != before {
        store(ctx, s);
    }
}

/// After everything is drawn: stops autoscroll when its scroller is gone or
/// on release after a drag (a quick click makes it stay on), and shows where
/// it started and which way it goes.
pub(crate) fn finish(ctx: &egui::Context, theme: &Theme) {
    let mut s = load(ctx);
    let Some(mut a) = s.active else { return };
    let (mid_down, pos, pressed, other, time) = ctx.input(|i| {
        (
            i.pointer.button_down(PointerButton::Middle),
            i.pointer.latest_pos(),
            i.pointer.any_pressed(),
            i.events.iter().any(|e| {
                matches!(e, Event::MouseWheel { delta, .. } if *delta != Vec2::ZERO) || matches!(e, Event::Key { pressed: true, .. })
            }),
            i.time,
        )
    });
    let stop = if a.seen != ctx.cumulative_pass_nr() {
        true
    } else if a.sticky {
        pressed || other
    } else {
        if pos.is_some_and(|p| p.distance(a.origin) > DRAG) {
            a.dragged = true;
        }
        if mid_down {
            false
        } else if a.dragged || time - a.since > HOLD {
            true
        } else {
            a.sticky = true;
            false
        }
    };
    if stop {
        s.active = None;
        store(ctx, s);
        return;
    }
    s.active = Some(a);
    store(ctx, s);
    if !a.scrolling() {
        return;
    }
    ctx.request_repaint();
    let both = a.axes.x && a.axes.y;
    let d = pos.map_or(Vec2::ZERO, |p| p - a.origin);
    let d = Vec2::new(if a.axes.x { d.x } else { 0.0 }, if a.axes.y { d.y } else { 0.0 });
    let still = d.x.abs() <= DEAD && d.y.abs() <= DEAD;
    ctx.set_cursor_icon(if still {
        if both {
            CursorIcon::AllScroll
        } else if a.axes.x {
            CursorIcon::ResizeHorizontal
        } else {
            CursorIcon::ResizeVertical
        }
    } else if d.y.abs() >= d.x.abs() {
        if d.y < 0.0 { CursorIcon::ResizeNorth } else { CursorIcon::ResizeSouth }
    } else if d.x < 0.0 {
        CursorIcon::ResizeWest
    } else {
        CursorIcon::ResizeEast
    });
    let p = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("xcmd-autoscroll-marker")));
    crate::panel::autoscroll_marker(&p, a.origin, a.axes.x, theme);
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2};

    fn input(events: Vec<Event>) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))),
            events,
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        }
    }

    fn middle(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, button: PointerButton::Middle, pressed, modifiers: egui::Modifiers::NONE }
    }

    fn primary(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
    }

    /// One frame of a long list in a scroll area, with a button at the top
    /// (counting its clicks); returns the list's offset.
    fn frame(ctx: &egui::Context, events: Vec<Event>, clicks: &mut usize) -> f32 {
        let mut raw = input(events);
        filter_input(ctx, &mut raw);
        let mut offset = 0.0;
        ctx.run_ui(raw, |ui| {
            let out = ScrollArea::vertical().id_salt("list").max_height(200.0).show_autoscroll(ui, |ui| {
                let button = ui.button("first");
                ui.ctx().data_mut(|d| d.insert_temp(Id::unique("button"), button.rect));
                if button.clicked() {
                    *clicks += 1;
                }
                for i in 0..200 {
                    ui.label(format!("row {i}"));
                }
            });
            offset = out.state.clamped_offset().y;
            finish(ui.ctx(), &Theme::light());
        })
        .drop_without_applying_deltas();
        offset
    }

    #[test]
    fn held_middle_button_scrolls_a_scroll_area_and_stops_on_release() {
        let ctx = egui::Context::default();
        let mut clicks = 0;
        let at = pos2(40.0, 60.0);
        frame(&ctx, vec![Event::PointerMoved(at)], &mut clicks);
        frame(&ctx, vec![middle(at, true)], &mut clicks);
        let below = at + vec2(0.0, 80.0);
        let mut offset = 0.0;
        for _ in 0..10 {
            offset = frame(&ctx, vec![Event::PointerMoved(below)], &mut clicks);
        }
        assert!(active(&ctx));
        assert!(offset > 50.0, "should have scrolled down: {offset}");
        frame(&ctx, vec![middle(below, false)], &mut clicks);
        assert!(!active(&ctx), "let go after moving: stops");
        let stopped = frame(&ctx, vec![], &mut clicks);
        assert_eq!(frame(&ctx, vec![], &mut clicks), stopped);

        // Back up, above where it starts.
        frame(&ctx, vec![middle(below, true)], &mut clicks);
        let above = below - vec2(0.0, 60.0);
        let mut up = stopped;
        for _ in 0..5 {
            up = frame(&ctx, vec![Event::PointerMoved(above)], &mut clicks);
        }
        assert!(up < stopped, "should have scrolled up: {stopped} -> {up}");
        frame(&ctx, vec![middle(above, false)], &mut clicks);
    }

    #[test]
    fn a_middle_click_keeps_scrolling_until_the_next_click_which_does_nothing_else() {
        let ctx = egui::Context::default();
        let mut clicks = 0;
        let at = pos2(40.0, 100.0);
        frame(&ctx, vec![Event::PointerMoved(at)], &mut clicks);
        frame(&ctx, vec![middle(at, true)], &mut clicks);
        frame(&ctx, vec![middle(at, false)], &mut clicks);
        assert!(active(&ctx), "a click without moving stays on");
        let mut offset = 0.0;
        for _ in 0..10 {
            offset = frame(&ctx, vec![Event::PointerMoved(at + vec2(0.0, 60.0))], &mut clicks);
        }
        assert!(offset > 20.0, "should keep scrolling: {offset}");

        // Scroll back to the top, where the button is, and click it: that
        // only stops autoscroll.
        for _ in 0..200 {
            offset = frame(&ctx, vec![Event::PointerMoved(at - vec2(0.0, 90.0))], &mut clicks);
        }
        assert_eq!(offset, 0.0);
        let button = ctx.data(|d| d.get_temp::<Rect>(Id::unique("button"))).unwrap().center();
        frame(&ctx, vec![Event::PointerMoved(button)], &mut clicks);
        frame(&ctx, vec![primary(button, true)], &mut clicks);
        frame(&ctx, vec![primary(button, false)], &mut clicks);
        assert!(!active(&ctx));
        assert_eq!(clicks, 0, "the click that stopped it must not press the button");
        frame(&ctx, vec![primary(button, true)], &mut clicks);
        frame(&ctx, vec![primary(button, false)], &mut clicks);
        assert_eq!(clicks, 1, "the next click works again");
    }

    #[test]
    fn escape_and_the_wheel_stop_a_sticky_autoscroll() {
        let ctx = egui::Context::default();
        let mut clicks = 0;
        let at = pos2(40.0, 100.0);
        let click = |ctx: &egui::Context, clicks: &mut usize| {
            frame(ctx, vec![Event::PointerMoved(at)], clicks);
            frame(ctx, vec![middle(at, true)], clicks);
            frame(ctx, vec![middle(at, false)], clicks);
            assert!(active(ctx));
        };
        click(&ctx, &mut clicks);
        let esc = Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let mut raw = input(vec![esc]);
        filter_input(&ctx, &mut raw);
        assert!(raw.events.is_empty(), "Esc only stops autoscroll");
        assert!(!active(&ctx));

        click(&ctx, &mut clicks);
        let wheel = Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&ctx, vec![wheel], &mut clicks);
        assert!(!active(&ctx));
    }

    #[test]
    fn only_the_area_it_started_over_scrolls() {
        let ctx = egui::Context::default();
        let mut offsets = [0.0; 2];
        let mut run = |events: Vec<Event>| {
            let mut raw = input(events);
            filter_input(&ctx, &mut raw);
            ctx.run_ui(raw, |ui| {
                ui.horizontal_top(|ui| {
                    for (i, offset) in offsets.iter_mut().enumerate() {
                        let out = ScrollArea::vertical().id_salt(i).max_height(200.0).max_width(150.0).auto_shrink([false, true]).show_autoscroll(ui, |ui| {
                            ui.vertical(|ui| {
                                for row in 0..200 {
                                    ui.label(format!("row {row}"));
                                }
                            });
                        });
                        *offset = out.state.clamped_offset().y;
                    }
                });
                finish(ui.ctx(), &Theme::light());
            })
            .drop_without_applying_deltas();
        };
        let at = pos2(250.0, 60.0);
        run(vec![Event::PointerMoved(at)]);
        run(vec![middle(at, true)]);
        for _ in 0..10 {
            run(vec![Event::PointerMoved(at + vec2(0.0, 80.0))]);
        }
        assert_eq!(offsets[0], 0.0);
        assert!(offsets[1] > 50.0, "{offsets:?}");
    }

    #[test]
    fn nothing_starts_where_nothing_needs_scrolling() {
        let ctx = egui::Context::default();
        let at = pos2(40.0, 20.0);
        for events in [vec![Event::PointerMoved(at)], vec![middle(at, true)], vec![Event::PointerMoved(at + vec2(0.0, 50.0))]] {
            ctx.run_ui(input(events), |ui| {
                ScrollArea::vertical().show_autoscroll(ui, |ui| ui.label("short"));
                finish(ui.ctx(), &Theme::light());
            })
            .drop_without_applying_deltas();
        }
        assert!(load(&ctx).active.is_none());
    }

    #[test]
    fn it_stops_when_its_scroller_is_no_longer_shown() {
        let ctx = egui::Context::default();
        let mut clicks = 0;
        let at = pos2(40.0, 60.0);
        frame(&ctx, vec![Event::PointerMoved(at)], &mut clicks);
        frame(&ctx, vec![middle(at, true)], &mut clicks);
        frame(&ctx, vec![middle(at, false)], &mut clicks);
        assert!(active(&ctx));
        ctx.run_ui(input(vec![]), |ui| finish(ui.ctx(), &Theme::light())).drop_without_applying_deltas();
        assert!(load(&ctx).active.is_none());
    }
}
