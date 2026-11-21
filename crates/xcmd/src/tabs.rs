//! The tab strip above each panel. Always shown; tabs keep their natural
//! width. The current tab is attached to its panel: it sits on the panel's
//! top edge, with no line between them (the panel leaves a gap in its
//! border under it; see `Panel::show`). A "+" button right after the last tab opens a new tab. When the
//! tabs don't fit, scroll arrows appear at both ends (like Firefox), the
//! mouse wheel scrolls the strip, and "+" stays pinned at the right end.

use std::time::Duration;

use eframe::egui::{self, accesskit, pos2, vec2, FontId, Id, Rect, Sense, Stroke, Ui};

use crate::panel::folder_icon;
use crate::theme::Theme;

pub const BAR_H: f32 = 28.0;
/// Rounding of the current tab's top corners.
const TAB_ROUND: f32 = 6.0;
/// Other tabs' hover highlight and the buttons' are inset this much at the
/// top and bottom: clear of the panel's edge (only the current tab touches
/// it), and centred on their contents.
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
const PAD_R: f32 = 6.0;
const CLICK: Sense = Sense { click: true, drag: false, focusable: false };

pub enum TabAction {
    Activate(usize),
    Close(usize),
    New,
    /// Dragged items were dropped onto this tab: into its folder.
    Drop(usize),
}

pub struct TabInfo {
    /// The virtual list of drives (shown with a drive icon).
    pub drives: bool,
    pub label: String,
    pub path: String,
    pub loading: bool,
    /// Items being dragged could be dropped into this tab's folder.
    pub drop_ok: bool,
    /// The current tab of a panel marked as the drop target: outlined like
    /// the panel's border then.
    pub drop_target: bool,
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
    theme: &Theme,
) -> TabBar {
    let mut actions = Vec::new();
    let mut attached = None;
    let mut current_target = false;
    // No item spacing: the panel starts right under the tabs.
    ui.spacing_mut().item_spacing.y = 0.0;
    let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), BAR_H), Sense::hover());
    // "+" goes right after the last tab; when the tabs overflow it is pinned
    // to the right edge (after the right scroll arrow), so it stays visible.
    let pinned_plus = Rect::from_min_size(pos2(outer.right() - BAR_H, outer.top()), vec2(BAR_H, BAR_H));
    let strip = Rect::from_min_max(outer.min, pos2(pinned_plus.left() - GAP, outer.bottom()));
    let font = FontId::proportional(13.0);
    let chrome = PAD_L + ICON + 8.0 + CLOSE + PAD_R;
    let ctx = ui.ctx().clone();

    // Scroll the current tab into view when it changes (new, closed, switched).
    let memo = Id::new(("xcmd-tabs-last", side));
    let state = (current, tabs.len());
    let follow = ctx.data(|d| d.get_temp::<(usize, usize)>(memo)) != Some(state);
    ctx.data_mut(|d| d.insert_temp(memo, state));

    let list_id = Id::new(("xcmd-tablist", side));
    ctx.accesskit_node_builder(list_id, |b| {
        b.set_role(accesskit::Role::TabList);
        b.set_bounds(ak_rect(outer));
        b.set_name(if side == 0 { "Left panel tabs" } else { "Right panel tabs" });
    });

    // Natural tab widths decide whether the arrows are needed.
    let widths: Vec<f32> = tabs
        .iter()
        .map(|t| {
            let text_w = ui.fonts(|f| f.layout_no_wrap(t.label.clone(), font.clone(), theme.text)).size().x;
            (text_w + chrome).clamp(MIN_W, MAX_W)
        })
        .collect();
    let content_w = widths.iter().sum::<f32>() + GAP * tabs.len().saturating_sub(1) as f32;
    let strip = Rect::from_min_size(strip.min, vec2(strip.width(), BAR_H));
    let overflow = content_w > strip.width();
    let plus_rect = if overflow {
        pinned_plus
    } else {
        Rect::from_min_size(pos2(strip.left() + content_w + GAP, outer.top()), vec2(BAR_H, BAR_H))
    };
    let (arrows, scroll_rect) = if overflow {
        let left = Rect::from_min_size(strip.min, vec2(ARROW_W, BAR_H));
        let right = Rect::from_min_size(pos2(strip.right() - ARROW_W, strip.top()), vec2(ARROW_W, BAR_H));
        (Some((left, right)), Rect::from_min_max(pos2(left.right() + 2.0, strip.top()), pos2(right.left() - 2.0, strip.bottom())))
    } else {
        (None, strip)
    };

    // Arrow buttons: a press scrolls one step, holding keeps scrolling.
    let memo_id = Id::new(("xcmd-tabs-scroll-memo", side));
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
            let resp = ui.interact(rect, Id::new(("xcmd-tab-arrow", side, dir as i32)), CLICK);
            let enabled = if dir < 0.0 { memo.offset > 0.5 } else { memo.offset < memo.max - 0.5 };
            // A click from assistive technology (no mouse involved) scrolls one
            // step; mouse clicks already scrolled when the button went down.
            if enabled && resp.clicked() && !ctx.input(|i| i.pointer.any_released()) {
                let base = memo.goal.unwrap_or(memo.offset);
                memo.goal = Some((base + dir * ARROW_STEP).clamp(0.0, memo.max.max(0.0)));
            }
            if enabled && resp.is_pointer_button_down_on() {
                let held_id = Id::new(("xcmd-tab-arrow-held", side, dir as i32));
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

    #[allow(deprecated)] // allocate_ui_at_rect: kept for compatibility across egui versions
    ui.allocate_ui_at_rect(scroll_rect, |ui| {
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
                ctx.with_accessibility_parent(list_id, || {
                    for (i, (t, w)) in tabs.iter().zip(&widths).enumerate() {
                        let (rect, _) = ui.allocate_exact_size(vec2(*w, BAR_H), Sense::hover());
                        if i == current && follow {
                            ui.scroll_to_rect(rect, None);
                        }
                        let target =
                            tab(ui, &ctx, side, i, t, rect, i == current, tabs.len(), panel_active, hover, theme, &mut actions);
                        current_target |= target && i == current;
                        if i == current {
                            let shown = rect.intersect(scroll_rect);
                            if shown.width() > 2.0 * TAB_ROUND {
                                attached = Some((shown.left(), shown.right()));
                            }
                        }
                    }
                });
            });
        });
        memo.offset = out.state.offset.x;
        memo.max = (out.content_size.x - out.inner_rect.width()).max(0.0);
        ctx.data_mut(|d| d.insert_temp(memo_id, memo));
    });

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
            b.set_name(if dir < 0.0 { "Scroll tabs left" } else { "Scroll tabs right" });
            b.set_bounds(ak_rect(rect));
            if enabled {
                b.set_default_action_verb(accesskit::DefaultActionVerb::Click);
            } else {
                b.set_disabled();
            }
        });
    }

    // "+" (new tab).
    let plus = ui.interact(plus_rect, Id::new(("xcmd-tab-new", side)), CLICK);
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
        b.set_name("New tab");
        b.set_bounds(ak_rect(plus_rect));
        b.set_default_action_verb(accesskit::DefaultActionVerb::Click);
    });
    if plus.clicked() {
        actions.push(TabAction::New);
    }
    if hover && plus.hovered() {
        plus.on_hover_text("New tab");
    }
    TabBar { actions, attached, current_target }
}

/// What `tab_bar` reports.
pub struct TabBar {
    pub actions: Vec<TabAction>,
    /// The horizontal extent of the current tab as shown (None when it is
    /// scrolled out of view): the panel leaves its border open there.
    pub attached: Option<(f32, f32)>,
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
) -> bool {
    let font = FontId::proportional(13.0);
    let chrome = PAD_L + ICON + 8.0 + CLOSE + PAD_R;
    let resp = ui.interact(rect, Id::new(("xcmd-tab", side, i)), CLICK);
    let close_rect =
        Rect::from_center_size(pos2(rect.right() - PAD_R - CLOSE / 2.0, rect.center().y), vec2(CLOSE, CLOSE));
    let close = ui.interact(close_rect, Id::new(("xcmd-tab-close", side, i)), CLICK);
    let hovered = hover && (resp.hovered() || close.hovered());
    let painter = ui.painter(); // clipped to the scroll area
    // Items dragged over it that can go into its folder.
    let drop_here = t.drop_ok
        && ctx.input(|inp| inp.pointer.latest_pos()).is_some_and(|p| rect.contains(p) && painter.clip_rect().contains(p));

    if selected {
        // The panel's surface, rising out of its top edge: rounded top
        // corners, open at the bottom where it joins the panel.
        // Same colour (and width) as the panel's border, which it continues.
        let (edge, width) = if t.drop_target || drop_here {
            (theme.accent, 2.0)
        } else if panel_active {
            (theme.border_active, 1.0)
        } else {
            (theme.border, 1.0)
        };
        let fill = Rect::from_min_max(rect.min, rect.max + vec2(0.0, 1.0));
        let round = egui::Rounding { nw: TAB_ROUND, ne: TAB_ROUND, sw: 0.0, se: 0.0 };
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
            painter.rect_stroke(lifted(rect).shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent));
        }
        ctx.set_cursor_icon(egui::CursorIcon::Copy);
        if ctx.input(|inp| inp.pointer.any_released()) {
            egui::DragAndDrop::clear_payload(ctx);
            actions.push(TabAction::Drop(i));
        }
    }

    // Everything centred between the window margin and the panel's edge.
    let icon_c = pos2(rect.left() + PAD_L + 7.0, rect.center().y);
    if t.drives {
        drive_icon(painter, icon_c, theme.file_icon);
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
    let galley = ui.fonts(|f| f.layout_job(job));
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
        b.set_name(format!("{}, {}", t.label, t.path));
        b.set_selected(selected);
        b.set_position_in_set(i + 1);
        b.set_size_of_set(count);
        if shown(rect).is_positive() {
            b.set_bounds(ak_rect(shown(rect)));
        }
        b.set_default_action_verb(accesskit::DefaultActionVerb::Click);
    });
    ctx.accesskit_node_builder(close.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_name(format!("Close tab {}", t.label));
        if shown(close_rect).is_positive() {
            b.set_bounds(ak_rect(shown(close_rect)));
        }
        if closable {
            b.set_default_action_verb(accesskit::DefaultActionVerb::Click);
        } else {
            b.set_disabled();
        }
    });

    if closable && (close.clicked() || resp.middle_clicked()) {
        actions.push(TabAction::Close(i));
    } else if resp.clicked() {
        actions.push(TabAction::Activate(i));
    }
    if hover && resp.hovered() && !t.path.is_empty() {
        resp.on_hover_text(&t.path);
    }
    drop_here
}

/// A disk drive: a flat box with a status light.
fn drive_icon(p: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let body = Rect::from_center_size(c + vec2(0.0, 1.0), vec2(14.0, 9.0));
    p.rect_stroke(body, 2.0, Stroke::new(1.2_f32, color));
    p.circle_filled(pos2(body.right() - 3.5, body.center().y), 1.3, color);
    p.hline(body.left() + 2.5..=body.left() + 6.5, body.center().y, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
}

fn ak_rect(r: Rect) -> accesskit::Rect {
    accesskit::Rect { x0: r.min.x.into(), y0: r.min.y.into(), x1: r.max.x.into(), y1: r.max.y.into() }
}
