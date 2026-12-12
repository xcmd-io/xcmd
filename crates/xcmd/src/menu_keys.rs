//! The keyboard in a menu: ↓ / ↑ go into it (to its first or last item)
//! from outside, then from item to item (egui moves the focus); the item
//! with the focus shows picked, as a hovered one is; Enter or Space
//! chooses it (egui's click on the focused item); Esc closes the menu.

use eframe::egui::{self, Id, Key, Modifiers, Rect, Shape, Ui};

/// Shows a menu's `contents` with the keyboard as above.
pub fn keyboard<R>(ui: &mut Ui, contents: impl FnOnce(&mut Ui) -> R) -> R {
    // Behind the items: the picked one's highlight, once it is known.
    let highlight = ui.painter().add(Shape::Noop);
    let (down, up) = ui.input(|i| {
        let pressed = |key| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: k, pressed: true, modifiers, .. } if *k == key && *modifiers == Modifiers::NONE));
        (pressed(Key::ArrowDown), pressed(Key::ArrowUp))
    });
    // The item with the focus looks as the picked one does, not pressed.
    let selection = ui.visuals().selection;
    let active = &mut ui.visuals_mut().widgets.active;
    active.weak_bg_fill = selection.bg_fill;
    active.bg_fill = selection.bg_fill;
    active.fg_stroke = selection.stroke;
    active.bg_stroke = egui::Stroke::NONE;
    let result = contents(ui);

    let ctx = ui.ctx().clone();
    let items = items(&ctx, ui.layer_id(), ui.min_rect());
    let focused = ctx.memory(|m| m.focused());
    let picked = match items.iter().find(|(id, _)| Some(*id) == focused) {
        Some(&(_, rect)) => Some(rect),
        // From outside the menu (the list, nothing): its first or last item.
        None if down || up => {
            let item = if down { items.first() } else { items.last() };
            item.map(|&(id, rect)| {
                ctx.memory_mut(|m| {
                    m.request_focus(id);
                    m.move_focus(egui::FocusDirection::None);
                });
                rect
            })
        }
        None => None,
    };
    if let Some(rect) = picked {
        let radius = ui.visuals().widgets.hovered.corner_radius;
        ui.painter().set(highlight, Shape::rect_filled(rect, radius, selection.bg_fill));
    }
    result
}

/// The items of a menu: what can be clicked (and is enabled) in `area` of
/// `layer`, in order.
fn items(ctx: &egui::Context, layer: egui::LayerId, area: Rect) -> Vec<(Id, Rect)> {
    ctx.viewport(|v| {
        v.this_pass
            .widgets
            .get_layer(layer)
            // Buttons, checkboxes: not text, which can be dragged over.
            .filter(|w| w.enabled && w.sense.senses_click() && !w.sense.senses_drag() && area.expand(1.0).contains_rect(w.rect))
            .map(|w| (w.id, w.rect))
            .collect()
    })
}
