//! The tab strip above each panel. Always shown; tabs keep their natural
//! width. The current tab is attached to its panel: it sits on the panel's
//! top edge, with no line between them (the panel leaves a gap in its
//! border under it; see `Panel::show`). A "+" button right after the last tab opens a new tab. When the
//! tabs don't fit, scroll arrows appear at both ends (like Firefox), the
//! mouse wheel scrolls the strip, and "+" stays pinned at the right end.
//! Tabs are dragged to reorder them, also into the other panel's strip.

use std::time::Duration;

use eframe::egui::{self, accesskit, pos2, vec2, FontId, Id, Rect, Sense, Stroke, Ui};

use crate::panel::folder_icon;
use crate::theme::Theme;

pub const BAR_H: f32 = 28.0;
/// Rounding of the current tab's top corners.
const TAB_ROUND: f32 = 6.0;
/// Other tabs' hover highlight and the buttons' are inset this much at the
/// top and bottom: clear of the panel's edge (only the current tab touches
/// it), and centered on their contents.
const INSET: f32 = 3.0;
/// Width of the scroll arrow buttons.
const ARROW_W: f32 = 22.0;
/// A click on an arrow scrolls about one tab.
const ARROW_STEP: f32 = 140.0;
/// Holding an arrow down scrolls continuously after this delay, this fast.
const HOLD_DELAY: f64 = 0.35;
const HOLD_SPEED: f32 = 700.0;

/// Click-scrolling glides to its target: speed proportional to the distance
/// left (ease-out, ~0.2 s for one step), but at least this fast.
const GLIDE_RATE: f32 = 14.0;
const GLIDE_MIN_SPEED: f32 = 400.0;

/// Scroll state of a strip, remembered between frames.
#[derive(Clone, Copy, Default)]
struct ScrollMemo {
    offset: f32,
    max: f32,
    /// Where a click-scroll is gliding to.
    goal: Option<f32>,
    /// Offset we set last frame (to notice the user scrolling meanwhile).
    last_set: Option<f32>,
}
const GAP: f32 = 4.0;
const MIN_W: f32 = 72.0;
const MAX_W: f32 = 200.0;
/// Puts the icon at the panel's text column (12 in from its edge).
const PAD_L: f32 = 12.0;
/// Icon width plus the gap before the label.
const ICON: f32 = 14.0 + 7.0;
const CLOSE: f32 = 16.0;
/// Width of ▾ (the drive menu, for a new tab), right after "+" and as wide, as in
/// Windows Terminal.
const DROP_W: f32 = BAR_H;
const PAD_R: f32 = 6.0;
const CLICK: Sense = Sense::CLICK;
/// Tabs are also dragged, to reorder them.
const TAB_SENSE: Sense = Sense::CLICK.union(Sense::DRAG);
/// While a tab is dragged, the others slide aside in this time (seconds).
pub(crate) const SLIDE_TIME: f32 = 0.12;
/// A tab dragged this close to the strip's ends scrolls it.
const DRAG_EDGE: f32 = 28.0;

/// A tab being dragged to another place, in its strip or into the other
/// panel's. Kept in egui's memory, where both strips see it. Separate from
/// dragging items (egui's drag-and-drop payload), so neither is mistaken
/// for the other.
#[derive(Clone, Debug)]
struct TabDrag {
    side: usize,
    from: usize,
    /// Pointer x minus the tab's left edge where the drag started.
    grab_dx: f32,
    width: f32,
    label: String,
    icon: Option<RootIcon>,
    /// Position it would get in the other strip, while over it (that strip
    /// works it out).
    over_other: Option<usize>,
    /// Esc pressed: ignored until the button is released.
    cancelled: bool,
}

fn drag_id() -> Id {
    Id::unique("xcmd-tab-drag")
}

fn strip_id(side: usize) -> Id {
    Id::unique(("xcmd-tab-strip", side))
}

/// A tab is being dragged (and not cancelled).
pub fn dragging(ctx: &egui::Context) -> bool {
    ctx.data(|m| m.get_temp::<TabDrag>(drag_id())).is_some_and(|d| !d.cancelled)
}

/// Esc: the tab goes back to its place.
pub fn cancel_drag(ctx: &egui::Context) {
    ctx.data_mut(|m| {
        if let Some(mut d) = m.get_temp::<TabDrag>(drag_id()) {
            d.cancelled = true;
            m.insert_temp(drag_id(), d);
        }
    });
}

/// Where a dragged tab lands: the position among the other tabs whose place
/// (where it would sit, `width` wide) has its center closest to `x`, the
/// dragged tab's center measured from the first tab's left edge. Pushed
/// against either end of the strip it always gets the first or last place,
/// however wide it is. `from`: the dragged tab's index if it is one of
/// `widths` (dragged within its strip); None if it comes from the other strip.
fn drop_index(widths: &[f32], from: Option<usize>, width: f32, x: f32) -> usize {
    drop_index_gap(widths, from, width, x, GAP)
}

/// [`drop_index`] for things `gap` apart (column headers use it too).
pub(crate) fn drop_index_gap(widths: &[f32], from: Option<usize>, width: f32, x: f32, gap: f32) -> usize {
    let mut best = (0, f32::INFINITY);
    let mut left = 0.0;
    let mut k = 0;
    let others = widths.iter().enumerate().filter(|&(i, _)| Some(i) != from).map(|(_, w)| *w);
    for w in others.map(Some).chain(std::iter::once(None)) {
        let d = (left + width / 2.0 - x).abs();
        if d < best.1 {
            best = (k, d);
        }
        if let Some(w) = w {
            left += w + gap;
            k += 1;
        }
    }
    best.0
}

/// How far each tab moves from its place to make room: `from` (the dragged
/// tab, if it is one of them) leaves its place, and a gap `width` wide
/// opens at position `to` among the others (none if `to` is None).
fn shifts(widths: &[f32], from: Option<usize>, to: Option<usize>, width: f32) -> Vec<f32> {
    shifts_gap(widths, from, to, width, GAP)
}

/// [`shifts`] for things `gap` apart (column headers use it too).
pub(crate) fn shifts_gap(widths: &[f32], from: Option<usize>, to: Option<usize>, width: f32, gap: f32) -> Vec<f32> {
    let mut out = vec![0.0; widths.len()];
    let (mut old, mut new, mut k) = (0.0, 0.0, 0);
    for (i, w) in widths.iter().enumerate() {
        if Some(i) != from {
            if Some(k) == to {
                new += width + gap;
            }
            out[i] = new - old;
            new += w + gap;
            k += 1;
        }
        old += w + gap;
    }
    out
}

pub enum TabAction {
    Activate(usize),
    Close(usize),
    CloseOthers(usize),
    CloseRight(usize),
    New,
    Reopen,
    MoveLeft(usize),
    MoveRight(usize),
    MoveTabToOther(usize),
    /// Dragged to another place in the strip; `to` is its position afterwards.
    Move { from: usize, to: usize },
    /// Dragged into the other panel's strip, to position `to` there.
    MoveToOther { from: usize, to: usize },
    /// Dragged items were dropped onto this tab: into its folder.
    Drop(usize),
    /// ▾ after "+": the drive menu, to open a place in a new tab.
    Drives,
}

pub struct TabInfo {
    /// An empty plugin root has the same icon as its places menu heading.
    pub icon: Option<RootIcon>,
    pub label: String,
    pub path: String,
    pub loading: bool,
    /// Items being dragged could be dropped into this tab's folder.
    pub drop_ok: bool,
    /// The current tab of a panel marked as the drop target: outlined like
    /// the panel's border then.
    pub drop_target: bool,
    /// The tab's list is filtered: shown with a funnel for an icon, so a
    /// half-empty folder is not taken for the real thing.
    pub filtered: bool,
    /// Compared in compare mode (said to screen readers; it shows in the
    /// panels drawn joined).
    pub compared: bool,
}

#[allow(clippy::too_many_arguments)]
/// Draws the strip; returns what the user did and the horizontal extent of
/// the current tab as shown (None when it is scrolled out of view), where
/// the panel below leaves its border open.
pub fn tab_bar(
    ui: &mut Ui,
    side: usize,
    tabs: &[TabInfo],
    current: usize,
    panel_active: bool,
    hover: bool,
    drives_open: bool,
    theme: &Theme,
) -> TabBar {
    let mut actions = Vec::new();
    let mut attached = None;
    let mut current_target = false;
    // No item spacing: the panel starts right under the tabs.
    ui.spacing_mut().item_spacing.y = 0.0;
    let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), BAR_H), Sense::hover());
    // "+" (and ▾ after it) go right after the last tab; when the tabs
    // overflow they are pinned to the right edge (after the right scroll
    // arrow), so they stay visible.
    let pinned_plus = Rect::from_min_size(pos2(outer.right() - BAR_H - DROP_W, outer.top()), vec2(BAR_H, BAR_H));
    let strip = Rect::from_min_max(outer.min, pos2(pinned_plus.left() - GAP, outer.bottom()));
    let font = FontId::proportional(13.0);
    let chrome = PAD_L + ICON + 8.0 + CLOSE + PAD_R;
    let ctx = ui.ctx().clone();

    // Dragging a tab to reorder it (see `TabDrag`).
    ctx.data_mut(|m| m.insert_temp(strip_id(side), outer));
    let pointer = ctx.input(|i| i.pointer.latest_pos());
    let mut drag: Option<TabDrag> = ctx.data(|m| m.get_temp(drag_id()));
    if drag.as_ref().is_some_and(|d| d.side == side && d.from >= tabs.len()) {
        // Its tab is gone (closed meanwhile).
        ctx.data_mut(|m| m.remove::<TabDrag>(drag_id()));
        drag = None;
    }
    let live = drag.clone().filter(|d| !d.cancelled);
    let near = |r: Rect| pointer.is_some_and(|p| r.expand2(vec2(0.0, BAR_H / 2.0)).contains(p));
    let over_this = near(outer);
    let over_other = ctx.data(|m| m.get_temp::<Rect>(strip_id(1 - side))).is_some_and(near);
    // No hover highlights under a dragged tab.
    let hover = hover && live.is_none();
    let drag_here = live.as_ref().is_some_and(|d| if d.side == side { !over_other } else { over_this });
    let gen_id = Id::unique(("xcmd-tab-gen", side));
    let mut drop_to: Option<usize> = None;
    let mut start: Option<(usize, Rect)> = None;

    // Scroll the current tab into view when it changes (new, closed, switched).
    let memo = Id::unique(("xcmd-tabs-last", side));
    let state = (current, tabs.len());
    let follow = ctx.data(|d| d.get_temp::<(usize, usize)>(memo)) != Some(state);
    ctx.data_mut(|d| d.insert_temp(memo, state));

    let list_id = Id::unique(("xcmd-tablist", side));
    ctx.accesskit_node_builder(list_id, |b| {
        b.set_role(accesskit::Role::TabList);
        b.set_bounds(ak_rect(outer));
        b.set_label(if side == 0 { "Left panel tabs" } else { "Right panel tabs" });
    });

    // Natural tab widths decide whether the arrows are needed.
    let widths: Vec<f32> = tabs
        .iter()
        .map(|t| {
            let text_w = ui.fonts_mut(|f| f.layout_no_wrap(t.label.clone(), font.clone(), theme.text)).size().x;
            (text_w + chrome).clamp(MIN_W, MAX_W)
        })
        .collect();
    let content_w = widths.iter().sum::<f32>() + GAP * tabs.len().saturating_sub(1) as f32;
    let strip = Rect::from_min_size(strip.min, vec2(strip.width(), BAR_H));
    let overflow = content_w > strip.width();
    // A new generation after each drop: the tabs are in their new places
    // then, so their slide starts from zero.
    let gen: u64 = ctx.data(|m| m.get_temp(gen_id)).unwrap_or(0);
    // "+" slides along with the tabs while one is dragged: right when a gap
    // opens for a tab from the other panel, left when this strip's dragged
    // tab is over the other one.
    let extra = match live.as_ref() {
        Some(d) if d.side != side && over_this => d.width + GAP,
        Some(d) if d.side == side && over_other => -(widths[d.from] + GAP),
        _ => 0.0,
    };
    let extra = ctx.animate_value_with_time(Id::unique(("xcmd-tab-plus-shift", side, gen)), extra, crate::system::motion(SLIDE_TIME));
    let plus_rect = if overflow {
        pinned_plus
    } else {
        let x = (strip.left() + content_w + GAP + extra).min(pinned_plus.left());
        Rect::from_min_size(pos2(x, outer.top()), vec2(BAR_H, BAR_H))
    };
    let (arrows, scroll_rect) = if overflow {
        let left = Rect::from_min_size(strip.min, vec2(ARROW_W, BAR_H));
        let right = Rect::from_min_size(pos2(strip.right() - ARROW_W, strip.top()), vec2(ARROW_W, BAR_H));
        (Some((left, right)), Rect::from_min_max(pos2(left.right() + 2.0, strip.top()), pos2(right.left() - 2.0, strip.bottom())))
    } else {
        (None, strip)
    };

    // Arrow buttons: a press scrolls one step, holding keeps scrolling.
    let memo_id = Id::unique(("xcmd-tabs-scroll-memo", side));
    let mut memo: ScrollMemo = ctx.data(|d| d.get_temp(memo_id)).unwrap_or_default();
    // Scrolled by other means (mouse wheel) during a glide: stop gliding.
    if let (Some(_), Some(set)) = (memo.goal, memo.last_set) {
        if (memo.offset - set).abs() > 1.0 {
            memo.goal = None;
        }
    }
    let mut target: Option<f32> = None;
    let mut arrow_buttons = Vec::new();
    if let Some((left, right)) = arrows {
        for (dir, rect) in [(-1.0_f32, left), (1.0_f32, right)] {
            let resp = ui.interact(rect, Id::unique(("xcmd-tab-arrow", side, dir as i32)), CLICK);
            let enabled = if dir < 0.0 { memo.offset > 0.5 } else { memo.offset < memo.max - 0.5 };
            // A click from assistive technology (no mouse involved) scrolls one
            // step; mouse clicks already scrolled when the button went down.
            if enabled && resp.clicked() && !ctx.input(|i| i.pointer.any_released()) {
                let base = memo.goal.unwrap_or(memo.offset);
                memo.goal = Some((base + dir * ARROW_STEP).clamp(0.0, memo.max.max(0.0)));
            }
            if enabled && resp.is_pointer_button_down_on() {
                let held_id = Id::unique(("xcmd-tab-arrow-held", side, dir as i32));
                let now = ctx.input(|i| i.time);
                let pressed = ctx.input(|i| i.pointer.primary_pressed());
                if pressed {
                    ctx.data_mut(|d| d.insert_temp(held_id, now));
                    // Glide one step; quick repeated clicks add up.
                    let base = memo.goal.unwrap_or(memo.offset);
                    memo.goal = Some((base + dir * ARROW_STEP).clamp(0.0, memo.max.max(0.0)));
                } else {
                    let since: f64 = ctx.data(|d| d.get_temp(held_id)).unwrap_or(now);
                    if now - since > HOLD_DELAY {
                        let dt = ctx.input(|i| i.stable_dt).min(0.1);
                        memo.goal = None; // holding drives the scroll directly
                        target = Some(memo.offset + dir * HOLD_SPEED * dt);
                    }
                    ctx.request_repaint_after(Duration::from_millis(16));
                }
            }
            arrow_buttons.push((dir, rect, resp, enabled));
        }
    }
    // A tab dragged near the ends scrolls the strip.
    if let (true, true, Some(p)) = (drag_here, overflow, pointer) {
        let dir = if p.x < scroll_rect.left() + DRAG_EDGE {
            -1.0
        } else if p.x > scroll_rect.right() - DRAG_EDGE {
            1.0
        } else {
            0.0
        };
        if dir != 0.0 {
            let dt = ctx.input(|i| i.stable_dt).min(0.1);
            memo.goal = None;
            target = Some(memo.offset + dir * HOLD_SPEED * dt);
            ctx.request_repaint();
        }
    }
    // Advance a click glide by one frame.
    if let (None, Some(goal)) = (target, memo.goal) {
        let left = goal - memo.offset;
        if left.abs() < 0.5 {
            target = Some(goal);
            memo.goal = None;
        } else {
            let dt = ctx.input(|i| i.stable_dt).min(0.05);
            let speed = (left.abs() * GLIDE_RATE).max(GLIDE_MIN_SPEED);
            target = Some(memo.offset + left.signum() * (speed * dt).min(left.abs()));
            ctx.request_repaint();
        }
    }
    let target = target.map(|t| t.clamp(0.0, memo.max.max(0.0)));
    memo.last_set = target;

    ui.scope_builder(egui::UiBuilder::new().max_rect(scroll_rect), |ui| {
        // No scrollbar; the ordinary mouse wheel scrolls the strip sideways.
        ui.style_mut().always_scroll_the_only_direction = true;
        let mut area = egui::ScrollArea::horizontal()
            .id_salt(("xcmd-tabs-scroll", side))
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
        if let Some(t) = target {
            area = area.horizontal_scroll_offset(t);
        }
        let out = area.show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(GAP, 0.0);
            ui.horizontal(|ui| {
                ui.scope_builder(egui::UiBuilder::new().accessibility_parent(list_id), |ui| {
                    // The tabs' places; while a tab is dragged they are drawn
                    // shifted from them.
                    let slots: Vec<Rect> =
                        widths.iter().map(|w| ui.allocate_exact_size(vec2(*w, BAR_H), Sense::hover()).0).collect();
                    if follow {
                        if let Some(r) = slots.get(current) {
                            ui.scroll_to_rect(*r, None);
                        }
                    }
                    let base = slots.first().map_or(scroll_rect.left(), |r| r.left());
                    let end = slots.last().map_or(base, |r| r.right());
                    let top = slots.first().map_or(scroll_rect.top(), |r| r.top());
                    let mut shift = vec![0.0; tabs.len()];
                    // This strip's dragged tab: following the pointer, or
                    // not shown while over the other strip.
                    let mut floating: Option<Rect> = None;
                    let mut ghost: Option<Rect> = None;
                    let dragged = live.as_ref().filter(|d| d.side == side).map(|d| d.from);
                    if let (Some(d), Some(p)) = (live.as_ref(), pointer) {
                        let left = p.x - d.grab_dx;
                        if d.side == side && over_other {
                            shift = shifts(&widths, Some(d.from), None, d.width);
                        } else if d.side == side {
                            let l = left.clamp(base, (end - d.width).max(base));
                            let to = drop_index(&widths, Some(d.from), d.width, l + d.width / 2.0 - base);
                            shift = shifts(&widths, Some(d.from), Some(to), d.width);
                            drop_to = Some(to);
                            floating = Some(Rect::from_min_size(pos2(l, top), vec2(d.width, BAR_H)));
                        } else if over_this {
                            // Coming from the other panel: a gap opens for it.
                            let l = left.clamp(base, end.max(base));
                            let to = drop_index(&widths, None, d.width, l + d.width / 2.0 - base);
                            shift = shifts(&widths, None, Some(to), d.width);
                            drop_to = Some(to);
                            ghost = Some(Rect::from_min_size(pos2(l, top), vec2(d.width, BAR_H)));
                        }
                    }
                    let mut attach = |rect: Rect| {
                        let shown = rect.intersect(scroll_rect);
                        if shown.width() > 2.0 * TAB_ROUND {
                            attached = Some((shown.left(), shown.right()));
                        }
                    };
                    for (i, t) in tabs.iter().enumerate() {
                        if Some(i) == dragged {
                            continue; // drawn last, on top
                        }
                        let dx = ctx.animate_value_with_time(Id::unique(("xcmd-tab-shift", side, gen, i)), shift[i], crate::system::motion(SLIDE_TIME));
                        let rect = slots[i].translate(vec2(dx, 0.0));
                        let (target, resp) =
                            tab(ui, &ctx, side, i, t, rect, i == current, tabs.len(), panel_active, hover, theme, &mut actions);
                        current_target |= target && i == current;
                        if i == current {
                            attach(rect);
                        }
                        // A panel's only tab stays put: it can't be reordered,
                        // nor leave its panel empty.
                        if live.is_none() && tabs.len() > 1 && resp.drag_started_by(egui::PointerButton::Primary) {
                            start = Some((i, rect));
                        }
                    }
                    if let Some(i) = dragged {
                        match floating {
                            Some(rect) => {
                                let _ = tab(ui, &ctx, side, i, &tabs[i], rect, i == current, tabs.len(), panel_active, false, theme, &mut actions);
                                if i == current {
                                    attach(rect);
                                }
                            }
                            // Over the other strip, which shows it: only keep
                            // the drag alive here.
                            None => {
                                let _ = ui.interact(slots[i], Id::unique(("xcmd-tab", side, i)), TAB_SENSE);
                            }
                        }
                    }
                    if let (Some(rect), Some(d)) = (ghost, live.as_ref()) {
                        draw_ghost(ui, rect, &d.label, d.icon, theme);
                    }
                });
            });
        });
        memo.offset = out.state.unclamped_offset().x;
        memo.max = (out.content_size.x - out.inner_rect.width()).max(0.0);
        ctx.data_mut(|d| d.insert_temp(memo_id, memo));
    });

    // Drag bookkeeping: start, where it would land in this strip, drop.
    if let (Some((from, rect)), Some(origin)) = (start, ctx.input(|i| i.pointer.press_origin())) {
        let t = &tabs[from];
        let d = TabDrag {
            side,
            from,
            grab_dx: origin.x - rect.left(),
            width: rect.width(),
            label: t.label.clone(),
            icon: t.icon,
            over_other: None,
            cancelled: false,
        };
        ctx.data_mut(|m| m.insert_temp(drag_id(), d));
    } else if let Some(d) = drag.as_ref() {
        if d.side != side {
            // Tell the dragged tab's strip where it would go here.
            let to = if over_this { drop_to } else { None };
            ctx.data_mut(|m| {
                if let Some(mut fresh) = m.get_temp::<TabDrag>(drag_id()) {
                    if fresh.over_other != to {
                        fresh.over_other = to;
                        m.insert_temp(drag_id(), fresh);
                    }
                }
            });
        } else if !ctx.input(|i| i.pointer.primary_down()) {
            // Released: dropped (unless cancelled with Esc).
            let fresh: TabDrag = ctx.data(|m| m.get_temp(drag_id())).unwrap_or_else(|| d.clone());
            ctx.data_mut(|m| {
                m.remove::<TabDrag>(drag_id());
                for s in 0..2 {
                    let g: u64 = m.get_temp(Id::unique(("xcmd-tab-gen", s))).unwrap_or(0);
                    m.insert_temp(Id::unique(("xcmd-tab-gen", s)), g + 1);
                }
            });
            if !fresh.cancelled {
                if over_other {
                    if let Some(to) = fresh.over_other {
                        actions.push(TabAction::MoveToOther { from: fresh.from, to });
                    }
                } else if let Some(to) = drop_to.filter(|&to| to != fresh.from) {
                    actions.push(TabAction::Move { from: fresh.from, to });
                }
            }
        }
    }

    for (dir, rect, resp, enabled) in arrow_buttons {
        let painter = ui.painter_at(rect);
        if enabled && hover && resp.hovered() {
            painter.rect_filled(lifted(rect), 6.0, theme.hover);
        }
        let color = if !enabled {
            theme.disabled
        } else if hover && resp.hovered() {
            theme.text
        } else {
            theme.muted
        };
        let c = rect.center();
        let (w, h) = (3.0 * dir, 5.0);
        let stroke = Stroke::new(1.6_f32, color);
        painter.line_segment([c + vec2(-w, -h), c + vec2(w, 0.0)], stroke);
        painter.line_segment([c + vec2(w, 0.0), c + vec2(-w, h)], stroke);
        ctx.accesskit_node_builder(resp.id, |b| {
            b.set_role(accesskit::Role::Button);
            b.set_label(if dir < 0.0 { "Scroll tabs left" } else { "Scroll tabs right" });
            b.set_bounds(ak_rect(rect));
            if enabled {
                b.add_action(accesskit::Action::Click);
            } else {
                b.set_disabled();
            }
        });
    }

    // "+" (new tab).
    let plus = ui.interact(plus_rect, Id::unique(("xcmd-tab-new", side)), CLICK);
    let painter = ui.painter_at(plus_rect);
    if hover && plus.hovered() {
        painter.rect_filled(lifted(plus_rect), 6.0, theme.hover);
    }
    let c = plus_rect.center();
    let color = if hover && plus.hovered() { theme.text } else { theme.muted };
    let stroke = Stroke::new(1.4_f32, color);
    painter.line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], stroke);
    painter.line_segment([c - vec2(0.0, 5.0), c + vec2(0.0, 5.0)], stroke);
    ctx.accesskit_node_builder(plus.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label("New tab");
        b.set_bounds(ak_rect(plus_rect));
        b.add_action(accesskit::Action::Click);
    });
    if plus.clicked() {
        actions.push(TabAction::New);
    }
    if hover && plus.hovered() {
        plus.on_hover_text("New tab");
    }

    // ▾: the drive menu, to open a place in a new tab (as in Windows
    // Terminal, where ▾ lists the profiles to open a new tab with).
    let drop_rect = Rect::from_min_size(pos2(plus_rect.right(), outer.top()), vec2(DROP_W, BAR_H));
    let menu = ui.interact(drop_rect, Id::unique(("xcmd-tab-drives", side)), CLICK);
    let painter = ui.painter_at(drop_rect);
    let lit = drives_open || (hover && menu.hovered());
    if lit {
        theme.fill(&painter, lifted(drop_rect), 6.0, if drives_open { theme.selection } else { theme.hover });
    }
    let c = drop_rect.center() + vec2(0.0, 1.0);
    let color = if lit { theme.text } else { theme.muted };
    let stroke = Stroke::new(1.4_f32, color);
    painter.line_segment([c + vec2(-3.5, -1.75), c + vec2(0.0, 1.75)], stroke);
    painter.line_segment([c + vec2(0.0, 1.75), c + vec2(3.5, -1.75)], stroke);
    ctx.accesskit_node_builder(menu.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label("New tab at a drive or place");
        b.set_expanded(drives_open);
        b.set_bounds(ak_rect(drop_rect));
        b.add_action(accesskit::Action::Click);
    });
    if menu.clicked() {
        actions.push(TabAction::Drives);
    }
    if hover && menu.hovered() && !drives_open {
        menu.on_hover_text("New tab at a drive or place");
    }
    TabBar { actions, attached, current_target, drives_button: drop_rect }
}

/// What `tab_bar` reports.
pub struct TabBar {
    pub actions: Vec<TabAction>,
    /// The horizontal extent of the current tab as shown (None when it is
    /// scrolled out of view): the panel leaves its border open there.
    pub attached: Option<(f32, f32)>,
    /// Where ▾ is: the drive menu opens under it.
    pub drives_button: Rect,
    /// Dragged items are over the current tab: its panel is marked as the
    /// drop target, as when they are over the panel.
    pub current_target: bool,
}

/// A hover highlight's area within `rect`.
fn lifted(rect: Rect) -> Rect {
    rect.shrink2(vec2(0.0, INSET))
}

#[allow(clippy::too_many_arguments)]
fn tab(
    ui: &mut Ui,
    ctx: &egui::Context,
    side: usize,
    i: usize,
    t: &TabInfo,
    rect: Rect,
    selected: bool,
    count: usize,
    panel_active: bool,
    hover: bool,
    theme: &Theme,
    actions: &mut Vec<TabAction>,
) -> (bool, egui::Response) {
    let font = FontId::proportional(13.0);
    let chrome = PAD_L + ICON + 8.0 + CLOSE + PAD_R;
    let resp = ui.interact(rect, Id::unique(("xcmd-tab", side, i)), TAB_SENSE);
    let close_rect =
        Rect::from_center_size(pos2(rect.right() - PAD_R - CLOSE / 2.0, rect.center().y), vec2(CLOSE, CLOSE));
    let close = ui.interact(close_rect, Id::unique(("xcmd-tab-close", side, i)), CLICK);
    let hovered = hover && (resp.hovered() || close.hovered());
    let painter = ui.painter(); // clipped to the scroll area
    // Items dragged over it that can go into its folder.
    let drop_here = t.drop_ok
        && ctx.input(|inp| inp.pointer.latest_pos()).is_some_and(|p| rect.contains(p) && painter.clip_rect().contains(p));

    if selected {
        // The panel's surface, rising out of its top edge: rounded top
        // corners, open at the bottom where it joins the panel.
        // Same color (and width) as the panel's border, which it continues.
        let (edge, width) = if t.drop_target || drop_here {
            (theme.accent, 2.0)
        } else if panel_active {
            (theme.border_active, 1.0)
        } else {
            (theme.border, 1.0)
        };
        let fill = Rect::from_min_max(rect.min, rect.max + vec2(0.0, 1.0));
        let round = egui::epaint::CornerRadiusF32 { nw: TAB_ROUND, ne: TAB_ROUND, sw: 0.0, se: 0.0 };
        painter.rect_filled(fill, round, theme.panel);
        // Down to where the panel's border line runs (its middle).
        let half = width / 2.0;
        let (l, r, top, b) = (rect.left() + half, rect.right() - half, rect.top() + half, rect.bottom() + half);
        let mut points = vec![pos2(l, b)];
        points.extend(crate::panel::arc(pos2(l + TAB_ROUND, top + TAB_ROUND), TAB_ROUND, 180.0, 270.0));
        points.extend(crate::panel::arc(pos2(r - TAB_ROUND, top + TAB_ROUND), TAB_ROUND, 270.0, 360.0));
        points.push(pos2(r, b));
        painter.add(egui::Shape::line(points, Stroke::new(width, edge)));
    } else if hovered {
        painter.rect_filled(lifted(rect), 6.0, theme.hover);
    }
    // Items dragged over it: marked as the target (the current tab like its
    // panel, which then is marked too; see `tab_bar`); released: dropped.
    if drop_here {
        if !selected {
            painter.rect_stroke(lifted(rect).shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
        }
        ctx.set_cursor_icon(egui::CursorIcon::Copy);
        if ctx.input(|inp| inp.pointer.any_released()) {
            egui::DragAndDrop::clear_payload(ctx);
            actions.push(TabAction::Drop(i));
        }
    }

    // Everything centered between the window margin and the panel's edge.
    let icon_c = pos2(rect.left() + PAD_L + 7.0, rect.center().y);
    if t.filtered {
        funnel_icon(painter, icon_c, theme.accent);
    } else if let Some(icon) = t.icon {
        root_icon(painter, icon_c, theme.file_icon, icon);
    } else {
        folder_icon(painter, icon_c, theme.folder, theme.folder_edge);
    }

    let color = if selected { theme.text } else { theme.muted };
    let mut job = egui::text::LayoutJob::simple_singleline(t.label.clone(), font, color);
    job.wrap = egui::text::TextWrapping {
        max_width: (rect.width() - chrome).max(8.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    painter.galley(pos2(rect.left() + PAD_L + ICON, rect.center().y - galley.size().y / 2.0), galley, color);

    // Close button: always on the current tab, on others while hovered.
    // Disabled when this is the only tab (the last tab can't be closed).
    let closable = count > 1;
    let close_hot = closable && hover && close.hovered();
    if selected || hovered {
        if close_hot {
            painter.circle_filled(close_rect.center(), CLOSE / 2.0, theme.hover);
        }
        let c = close_rect.center();
        let d = 3.5;
        let color = if !closable {
            theme.disabled
        } else if close_hot {
            theme.text
        } else {
            theme.muted
        };
        let stroke = Stroke::new(1.3_f32, color);
        painter.line_segment([c + vec2(-d, -d), c + vec2(d, d)], stroke);
        painter.line_segment([c + vec2(-d, d), c + vec2(d, -d)], stroke);
    } else if t.loading {
        painter.circle_filled(close_rect.center(), 2.5, theme.accent);
    }

    // Visible part only: a tab scrolled out of view has no bounds.
    let clip = ui.clip_rect();
    let shown = |r: Rect| r.intersect(clip);
    ctx.accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Tab);
        let filtered = if t.filtered { ", filtered" } else { "" };
        let compared = if t.compared { ", compared" } else { "" };
        b.set_label(format!("{}, {}{filtered}{compared}", t.label, t.path));
        b.set_selected(selected);
        b.set_position_in_set(i + 1);
        b.set_size_of_set(count);
        if shown(rect).is_positive() {
            b.set_bounds(ak_rect(shown(rect)));
        }
        b.add_action(accesskit::Action::Click);
    });
    ctx.accesskit_node_builder(close.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(format!("Close tab {}", t.label));
        if shown(close_rect).is_positive() {
            b.set_bounds(ak_rect(shown(close_rect)));
        }
        if closable {
            b.add_action(accesskit::Action::Click);
        } else {
            b.set_disabled();
        }
    });

    if closable && (close.clicked() || resp.middle_clicked()) {
        actions.push(TabAction::Close(i));
    } else if resp.clicked() {
        actions.push(TabAction::Activate(i));
    }
    if resp.secondary_clicked() {
        actions.push(TabAction::Activate(i));
    }
    resp.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| {
        ui.set_min_width(190.0);
        if ui.button("New tab").clicked() {
            actions.push(TabAction::New);
            ui.close();
        }
        if closable && ui.button("Close tab").clicked() {
            actions.push(TabAction::Close(i));
            ui.close();
        }
        if closable && ui.button("Close all other tabs").clicked() {
            actions.push(TabAction::CloseOthers(i));
            ui.close();
        }
        if i + 1 < count && ui.button("Close all tabs to the right").clicked() {
            actions.push(TabAction::CloseRight(i));
            ui.close();
        }
        if ui.button("Reopen closed tab").clicked() {
            actions.push(TabAction::Reopen);
            ui.close();
        }
        ui.separator();
        if i > 0 && ui.button("Move tab left").clicked() {
            actions.push(TabAction::MoveLeft(i));
            ui.close();
        }
        if i + 1 < count && ui.button("Move tab right").clicked() {
            actions.push(TabAction::MoveRight(i));
            ui.close();
        }
        if ui.button("Move tab to other panel").clicked() {
            actions.push(TabAction::MoveTabToOther(i));
            ui.close();
        }
    }));
    if hover && resp.hovered() && !t.path.is_empty() {
        resp.clone().on_hover_text(&t.path);
    }
    (drop_here, resp)
}

/// A tab dragged in from the other panel: drawn where it would go.
fn draw_ghost(ui: &Ui, rect: Rect, label: &str, icon: Option<RootIcon>, theme: &Theme) {
    let painter = ui.painter();
    painter.rect(lifted(rect), 6.0, theme.panel, Stroke::new(1.0_f32, theme.border_active), egui::StrokeKind::Middle);
    let icon_c = pos2(rect.left() + PAD_L + 7.0, rect.center().y);
    if let Some(icon) = icon {
        root_icon(painter, icon_c, theme.file_icon, icon);
    } else {
        folder_icon(painter, icon_c, theme.folder, theme.folder_edge);
    }
    let chrome = PAD_L + ICON + 8.0 + CLOSE + PAD_R;
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), FontId::proportional(13.0), theme.text);
    job.wrap = egui::text::TextWrapping {
        max_width: (rect.width() - chrome).max(8.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    painter.galley(pos2(rect.left() + PAD_L + ICON, rect.center().y - galley.size().y / 2.0), galley, theme.text);
}

/// A disk drive: a flat box with a status light.
pub(crate) fn drive_icon(p: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let body = Rect::from_center_size(c + vec2(0.0, 1.0), vec2(14.0, 9.0));
    p.rect_stroke(body, 2.0, Stroke::new(1.2_f32, color), egui::StrokeKind::Middle);
    p.circle_filled(pos2(body.right() - 3.5, body.center().y), 1.3, color);
    p.hline(body.left() + 2.5..=body.left() + 6.5, body.center().y, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
}

/// The icon name of the app's own Bookmarks location (plugins use those of
/// `xcmd_protocol::root_icon`).
pub(crate) const BOOKMARK_ICON: &str = "bookmark";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootIcon {
    /// The local plugin's: its drives and places.
    Computer,
    Drive,
    Bucket,
    Terminal,
    /// A database server's (SQL Server's).
    Database,
    /// Servers on the internet (FTP's, WebDAV's).
    Globe,
    /// Shared folders (SMB's), and a network drive: a drive on a cable.
    Network,
    /// Phones and tablets (Android's).
    Phone,
    /// Cloud drives (OneDrive's, Dropbox's, Google Drive's).
    Cloud,
    /// The drive menu's Bookmarks group.
    Bookmark,
    /// An archive plugin's (ZIP's), where Settings lists plugins.
    Archive,
}

impl RootIcon {
    pub(crate) fn from_name(name: Option<&str>) -> Self {
        match name {
            Some(xcmd_protocol::root_icon::COMPUTER) => Self::Computer,
            Some(xcmd_protocol::root_icon::BUCKET) => Self::Bucket,
            Some(xcmd_protocol::root_icon::TERMINAL) => Self::Terminal,
            Some(xcmd_protocol::root_icon::DATABASE) => Self::Database,
            Some(xcmd_protocol::root_icon::GLOBE) => Self::Globe,
            Some(xcmd_protocol::root_icon::NETWORK) => Self::Network,
            Some(xcmd_protocol::root_icon::PHONE) => Self::Phone,
            Some(xcmd_protocol::root_icon::CLOUD) => Self::Cloud,
            Some(BOOKMARK_ICON) => Self::Bookmark,
            _ => Self::Drive,
        }
    }
}

pub(crate) fn root_icon(p: &egui::Painter, c: egui::Pos2, color: egui::Color32, icon: RootIcon) {
    let stroke = Stroke::new(1.2, color);
    match icon {
        // A monitor on its stand.
        RootIcon::Computer => {
            p.rect_stroke(Rect::from_min_max(c + vec2(-7.0, -6.0), c + vec2(7.0, 3.0)), 1.5, stroke, egui::StrokeKind::Middle);
            p.vline(c.x, c.y + 3.0..=c.y + 6.0, stroke);
            p.hline(c.x - 4.0..=c.x + 4.0, c.y + 6.0, stroke);
        }
        RootIcon::Drive => drive_icon(p, c, color),
        RootIcon::Bucket => {
            p.add(egui::Shape::line(vec![c + vec2(-6.0, -4.5), c + vec2(-4.5, 5.0), c + vec2(4.5, 5.0), c + vec2(6.0, -4.5), c + vec2(-6.0, -4.5)], stroke));
            p.hline(c.x - 6.0..=c.x + 6.0, c.y - 2.5, stroke);
        }
        RootIcon::Terminal => {
            p.rect_stroke(Rect::from_center_size(c, vec2(14.0, 11.0)), 1.5, stroke, egui::StrokeKind::Middle);
            p.add(egui::Shape::line(vec![c + vec2(-4.5, -2.0), c + vec2(-1.5, 0.0), c + vec2(-4.5, 2.0)], stroke));
            p.hline(c.x..=c.x + 4.0, c.y + 2.5, stroke);
        }
        // A cylinder: its top, sides, a band and its bottom's front.
        RootIcon::Database => {
            let (rx, ry) = (5.5, 2.0);
            let arc = |y: f32, from: f32, to: f32| -> Vec<egui::Pos2> {
                (0..=16).map(|i| from + (to - from) * i as f32 / 16.0).map(|a| c + vec2(rx * a.cos(), y + ry * a.sin())).collect()
            };
            let pi = std::f32::consts::PI;
            p.add(egui::Shape::closed_line(arc(-4.5, 0.0, 2.0 * pi), stroke));
            p.add(egui::Shape::line(arc(0.0, 0.0, pi), stroke));
            p.add(egui::Shape::line(arc(4.5, 0.0, pi), stroke));
            p.vline(c.x - rx, c.y - 4.5..=c.y + 4.5, stroke);
            p.vline(c.x + rx, c.y - 4.5..=c.y + 4.5, stroke);
        }
        // A circle with its equator and a meridian on each side.
        RootIcon::Globe => {
            p.circle_stroke(c, 6.5, stroke);
            p.hline(c.x - 6.5..=c.x + 6.5, c.y, stroke);
            let meridian = (0..32).map(|i| std::f32::consts::TAU * i as f32 / 32.0).map(|a| c + vec2(2.9 * a.cos(), 6.5 * a.sin()));
            p.add(egui::Shape::closed_line(meridian.collect(), stroke));
        }
        // A drive, and under it the cable it hangs on.
        RootIcon::Network => {
            let body = Rect::from_min_max(c + vec2(-7.0, -6.0), c + vec2(7.0, 1.0));
            p.rect_stroke(body, 2.0, stroke, egui::StrokeKind::Middle);
            p.circle_filled(pos2(body.right() - 3.5, body.center().y), 1.3, color);
            p.hline(body.left() + 2.5..=body.left() + 6.5, body.center().y, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
            p.vline(c.x, c.y + 1.0..=c.y + 5.0, stroke);
            p.hline(c.x - 7.0..=c.x + 7.0, c.y + 5.0, stroke);
            p.circle_filled(c + vec2(0.0, 5.0), 1.9, color);
        }
        // Upright, with the bar at the bottom of its screen.
        RootIcon::Phone => {
            p.rect_stroke(Rect::from_center_size(c, vec2(8.5, 13.0)), 1.8, stroke, egui::StrokeKind::Middle);
            p.hline(c.x - 1.5..=c.x + 1.5, c.y + 4.0, stroke);
        }
        // Three round puffs on a flat base: an arc of each (its center,
        // radius, and from and to where it meets the next, in degrees).
        RootIcon::Cloud => {
            let puffs = [(-3.9, 1.7, 2.8, 90.0, 256.0), (-0.4, -1.0, 4.2, 180.0, 359.0), (4.1, 1.7, 2.8, -96.0, 90.0_f32)];
            let outline = puffs.iter().enumerate().flat_map(|(n, &(x, y, r, from, to))| {
                // (The arcs meet: not that point twice.)
                (usize::from(n > 0)..=12).map(move |i| {
                    let a = (from + (to - from) * i as f32 / 12.0).to_radians();
                    c + vec2(x + r * a.cos(), y + r * a.sin())
                })
            });
            p.add(egui::Shape::closed_line(outline.collect(), stroke));
        }
        // A ribbon with a notch at the bottom.
        RootIcon::Bookmark => {
            let pts = vec![c + vec2(-4.0, -6.0), c + vec2(4.0, -6.0), c + vec2(4.0, 6.0), c + vec2(0.0, 2.5), c + vec2(-4.0, 6.0), c + vec2(-4.0, -6.0)];
            p.add(egui::Shape::line(pts, stroke));
        }
        // A page with a zipper, as the panels draw a ZIP file.
        RootIcon::Archive => {
            p.rect_stroke(Rect::from_center_size(c, vec2(10.0, 13.0)), 2.0, stroke, egui::StrokeKind::Middle);
            let zip = vec![c + vec2(-1.0, -4.5), c + vec2(1.0, -3.0), c + vec2(-1.0, -1.5), c + vec2(1.0, 0.0), c + vec2(-1.0, 1.5)];
            p.add(egui::Shape::line(zip, Stroke::new(1.0, color)));
            p.rect_filled(Rect::from_center_size(c + vec2(0.0, 3.5), vec2(2.5, 2.5)), 0.5, color);
        }
    }
}

/// A filter funnel, for a filtered tab.
fn funnel_icon(p: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let cup = vec![c + vec2(-6.0, -5.0), c + vec2(6.0, -5.0), c + vec2(1.5, 0.5), c + vec2(-1.5, 0.5)];
    p.add(egui::Shape::convex_polygon(cup, color, Stroke::NONE));
    p.rect_filled(Rect::from_min_max(c + vec2(-1.5, 0.0), c + vec2(1.5, 5.5)), 0.5, color);
}

fn ak_rect(r: Rect) -> accesskit::Rect {
    accesskit::Rect { x0: r.min.x.into(), y0: r.min.y.into(), x1: r.max.x.into(), y1: r.max.y.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: [f32; 3] = [100.0, 100.0, 100.0];

    #[test]
    fn tab_strip_exposes_tabs_under_the_accessible_list() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tabs = [TabInfo {
            icon: None,
            label: "Home".to_owned(),
            path: "home".to_owned(),
            loading: false,
            drop_ok: false,
            drop_target: false,
            filtered: false,
            compared: false,
        }];
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 400.0))),
            ..Default::default()
        };
        let mut status = crate::status::StatusBar::new();
        let mut output = ctx.run_ui(input, |ui| {
            let view = crate::status::StatusView { tasks: &[], message: None, update: None };
            status.show(ui, &Theme::light(), &view);
            assert!((ui.available_rect_before_wrap().bottom() - (400.0 - crate::status::BAR_H)).abs() < 0.01);
            tab_bar(ui, 0, &tabs, 0, true, true, false, &Theme::light());
        });
        let tree = output.platform_output.accesskit_update.take().expect("accessibility tree");
        output.drop_without_applying_deltas();
        let list = tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::TabList).expect("tab list");
        assert!(list.1.children().iter().any(|id| {
            tree.nodes.iter().find(|(node_id, _)| node_id == id).is_some_and(|(_, group)| {
                group.children().iter().any(|child| {
                    tree.nodes.iter().any(|(node_id, node)| node_id == child && node.role() == accesskit::Role::Tab)
                })
            })
        }));
    }

    #[test]
    fn drop_index_picks_the_nearest_place() {
        // Within the strip; places' centers at 50, 154, 258.
        assert_eq!(drop_index(&W, Some(0), 100.0, 50.0), 0);
        assert_eq!(drop_index(&W, Some(0), 100.0, 101.0), 0);
        assert_eq!(drop_index(&W, Some(0), 100.0, 103.0), 1);
        assert_eq!(drop_index(&W, Some(0), 100.0, 400.0), 2);
        assert_eq!(drop_index(&W, Some(2), 100.0, 10.0), 0);
        assert_eq!(drop_index(&W, Some(2), 100.0, 110.0), 1);
        // A wide tab pushed against the start (its center at half its width)
        // still goes first, past a narrow first tab.
        let narrow_first = [72.0, 100.0, 200.0];
        assert_eq!(drop_index(&narrow_first, Some(2), 200.0, 100.0), 0);
        // ... and a narrow one pushed against the end goes last.
        let end = 72.0 + 100.0 + 200.0 + 2.0 * GAP;
        assert_eq!(drop_index(&narrow_first, Some(0), 72.0, end - 36.0), 2);
        // From the other strip (50 wide): any of 0..=3.
        assert_eq!(drop_index(&W, None, 50.0, 0.0), 0);
        assert_eq!(drop_index(&W, None, 50.0, 200.0), 2);
        assert_eq!(drop_index(&W, None, 50.0, 999.0), 3);
        assert_eq!(drop_index(&[], None, 50.0, 50.0), 0);
    }

    #[test]
    fn shifts_make_room() {
        let step = 100.0 + GAP;
        // Nowhere to go: nothing moves.
        assert_eq!(shifts(&W, Some(1), Some(1), 100.0), [0.0, 0.0, 0.0]);
        // The first tab dragged to the middle: the second takes its place.
        assert_eq!(shifts(&W, Some(0), Some(1), 100.0), [0.0, -step, 0.0]);
        // The last dragged to the front: the others move right.
        assert_eq!(shifts(&W, Some(2), Some(0), 100.0), [step, step, 0.0]);
        // Dragged out to the other strip: the gap closes.
        assert_eq!(shifts(&W, Some(0), None, 100.0), [0.0, -step, -step]);
        // Coming in from the other strip, 50 wide, before the second tab.
        assert_eq!(shifts(&W, None, Some(1), 50.0), [0.0, 50.0 + GAP, 50.0 + GAP]);
        // ... or after the last one: nothing moves.
        assert_eq!(shifts(&W, None, Some(3), 50.0), [0.0, 0.0, 0.0]);
    }
}
