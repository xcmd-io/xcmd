//! Dragging items out of xcmd on macOS: into Finder, the desktop, Mail or
//! any app that takes files.
//!
//! The drag is handed to AppKit with one dragging item per file (its file
//! URL, drawn with its Finder icon), started from the main window's view
//! with the mouse event being handled. Unlike Windows' drag, AppKit's runs
//! on after this returns: its end is reported to the source object, kept
//! here until then, and picked up with [`finished`].
//!
//! The source offers a copy, or a move while Shift is held, the same rule
//! as inside xcmd (and on Windows); the target does the work.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent,
    NSEventModifierFlags, NSEventType, NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};

use super::Outcome;

/// How the last drag ended: 0 not yet (or already reported), then
/// 1 nothing dropped, 2 copied, 3 moved.
static ENDED: AtomicU8 = AtomicU8::new(0);

thread_local! {
    /// The source of the drag under way (AppKit doesn't keep it).
    static SOURCE: RefCell<Option<Retained<DragSource>>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "XcmdDragSource"]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation_mask(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            // Asked again as the keys change, so the target's pointer
            // follows Shift.
            if NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Shift) {
                NSDragOperation::Move
            } else {
                NSDragOperation::Copy
            }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _point: NSPoint, operation: NSDragOperation) {
            let outcome = if operation.contains(NSDragOperation::Move) {
                3
            } else if operation.contains(NSDragOperation::Copy) {
                2
            } else {
                1
            };
            ENDED.store(outcome, Ordering::SeqCst);
            release_mouse(self.mtm());
        }
    }
);

impl DragSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: NSObject's plain `init`.
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

/// The view's mouse-up never comes after a drag: AppKit's drag took it. So
/// one is posted, for winit and egui to see the button released (as on
/// Windows).
fn release_mouse(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let Some(window) = app.keyWindow().or_else(|| app.mainWindow()) else { return };
    let location = window.mouseLocationOutsideOfEventStream();
    let up = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseUp,
        location,
        NSEventModifierFlags::empty(),
        0.0,
        window.windowNumber(),
        None,
        0,
        1,
        0.0,
    );
    if let Some(up) = up {
        app.postEvent_atStart(&up, false);
    }
}

/// Starts a drag of `paths` from the main window. Some(Started) if it
/// started (its end comes from [`finished`]); None if it can't be (not in
/// a mouse drag, or no window).
pub fn drag_out(paths: &[String]) -> Option<Outcome> {
    let mtm = MainThreadMarker::new()?;
    let app = NSApplication::sharedApplication(mtm);
    // AppKit wants the mouse event the drag comes from.
    let event = app.currentEvent()?;
    let kind = event.r#type();
    if kind != NSEventType::LeftMouseDragged && kind != NSEventType::LeftMouseDown {
        return None;
    }
    let window = app.keyWindow().or_else(|| app.mainWindow())?;
    let view = window.contentView()?;
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let workspace = NSWorkspace::sharedWorkspace();
    let mut items = Vec::with_capacity(paths.len());
    for (i, path) in paths.iter().enumerate() {
        let path = NSString::from_str(path);
        let url = NSURL::fileURLWithPath(&path);
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), ProtocolObject::from_ref(&*url));
        let icon = workspace.iconForFile(&path);
        // A small stack of icons under the pointer.
        let step = 4.0 * i.min(4) as f64;
        let frame = NSRect::new(NSPoint::new(at.x - 16.0 + step, at.y - 16.0 - step), NSSize::new(32.0, 32.0));
        // SAFETY: an image is what the contents of a dragging item may be.
        unsafe { item.setDraggingFrame_contents(frame, Some(icon.as_ref())) };
        items.push(item);
    }
    if items.is_empty() {
        return None;
    }
    let items = NSArray::from_retained_slice(&items);
    let source = DragSource::new(mtm);
    ENDED.store(0, Ordering::SeqCst);
    let session = view.beginDraggingSessionWithItems_event_source(&items, &event, ProtocolObject::from_ref(&*source));
    session.setAnimatesToStartingPositionsOnCancelOrFail(true);
    SOURCE.with(|s| *s.borrow_mut() = Some(source));
    Some(Outcome::Started)
}

/// How the drag started last ended, once: None while it goes on (or if
/// it was already reported).
pub fn finished() -> Option<Outcome> {
    let outcome = match ENDED.swap(0, Ordering::SeqCst) {
        1 => Outcome::None,
        2 => Outcome::Copied,
        3 => Outcome::Moved,
        _ => return None,
    };
    SOURCE.with(|s| s.borrow_mut().take());
    Some(outcome)
}
