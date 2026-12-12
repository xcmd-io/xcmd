//! The blinking of the text cursors we draw ourselves (the viewer's, our
//! text fields'), as the system says: how fast, and for how long after the
//! last change (then it stays on, and nothing is redrawn for it). Moving,
//! or showing up, it starts again from on.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use eframe::egui::{self, Context, Id};

/// How the cursor blinks: on (and off) for `half`, until `timeout` after it
/// last moved. `None`: it doesn't blink.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Blink {
    pub half: f64,
    pub timeout: Option<f64>,
}

/// The system's setting.
pub fn blink() -> Option<Blink> {
    system()
}

#[cfg(windows)]
fn system() -> Option<Blink> {
    #[link(name = "user32")]
    extern "system" {
        fn GetCaretBlinkTime() -> u32;
        fn SystemParametersInfoW(action: u32, param: u32, value: *mut core::ffi::c_void, ini: u32) -> i32;
    }
    const INFINITE: u32 = u32::MAX;
    const SPI_GETCARETTIMEOUT: u32 = 0x2022;
    // SAFETY: Takes no arguments.
    let ms = unsafe { GetCaretBlinkTime() };
    if ms == 0 || ms == INFINITE {
        return None; // "None" in the keyboard settings
    }
    let mut timeout: u32 = 5000;
    // SAFETY: SPI_GETCARETTIMEOUT writes one u32 to `value`.
    let ok = unsafe { SystemParametersInfoW(SPI_GETCARETTIMEOUT, 0, std::ptr::addr_of_mut!(timeout).cast(), 0) } != 0;
    let timeout = if !ok {
        Some(5.0)
    } else if timeout == INFINITE || timeout == 0 {
        None
    } else {
        Some(f64::from(timeout) / 1000.0)
    };
    Some(Blink { half: f64::from(ms) / 1000.0, timeout })
}

/// Elsewhere: as GTK's default, half a second, for ten seconds.
#[cfg(not(windows))]
fn system() -> Option<Blink> {
    Some(Blink { half: 0.5, timeout: Some(10.0) })
}

/// Whether a cursor at `at` (anything that changes when it moves) is shown
/// this frame. Call it every frame the cursor is drawn, and only then: a
/// frame without it starts the next one from on.
pub fn visible(ctx: &Context, at: impl Hash) -> bool {
    visible_with(ctx, at, blink())
}

fn visible_with(ctx: &Context, at: impl Hash, blink: Option<Blink>) -> bool {
    let mut h = DefaultHasher::new();
    at.hash(&mut h);
    let at = h.finish();
    let now = ctx.input(|i| i.time);
    let pass = ctx.cumulative_pass_nr();
    let id = Id::unique("xcmd-caret").with(ctx.viewport_id());
    // Where it was, since when, and in which pass it was last drawn.
    let since = ctx.data_mut(|d| {
        let e = d.get_temp_mut_or_insert_with(id, || (at, now, pass));
        if e.0 != at || pass > e.2 + 1 {
            *e = (at, now, pass);
        }
        e.2 = pass;
        e.1
    });
    let Some(Blink { half, timeout }) = blink.filter(|b| b.half > 0.0) else { return true };
    let t = (now - since).max(0.0);
    if timeout.is_some_and(|out| t >= out) {
        return true;
    }
    let phase = (t / half).floor();
    // Wake up for the next change: the other half, or the end of blinking.
    let mut wait = (phase + 1.0) * half - t;
    if let Some(out) = timeout {
        wait = wait.min(out - t);
    }
    ctx.request_repaint_after(Duration::from_secs_f64(wait.max(0.001)));
    (phase as u64).is_multiple_of(2)
}

/// egui's own text fields (in dialogs) blink at the same rate.
pub fn style(style: &mut egui::Style) {
    let c = &mut style.visuals.text_cursor;
    match blink() {
        Some(b) => {
            c.blink = true;
            c.on_duration = b.half as f32;
            c.off_duration = b.half as f32;
        }
        None => c.blink = false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::RawInput;

    /// Shown at `time` (one frame), for the cursor at `at`.
    fn frame(ctx: &Context, time: f64, at: u32, b: Option<Blink>) -> bool {
        let mut shown = false;
        let input = RawInput { time: Some(time), ..Default::default() };
        ctx.run_ui(input, |ui| shown = visible_with(ui.ctx(), at, b)).drop_without_applying_deltas();
        shown
    }

    #[test]
    fn blinks_until_the_timeout_and_starts_again_when_moved() {
        let ctx = Context::default();
        let b = Some(Blink { half: 0.5, timeout: Some(5.0) });
        assert!(frame(&ctx, 10.0, 1, b), "on when it appears");
        assert!(frame(&ctx, 10.4, 1, b));
        assert!(!frame(&ctx, 10.6, 1, b), "off for the second half");
        assert!(frame(&ctx, 11.1, 1, b));
        assert!(!frame(&ctx, 14.7, 1, b));
        assert!(frame(&ctx, 15.1, 1, b), "then on for good");
        assert!(frame(&ctx, 15.7, 1, b));
        // Moved: on, blinking again.
        assert!(frame(&ctx, 20.0, 2, b));
        assert!(!frame(&ctx, 20.6, 2, b));
    }

    #[test]
    fn a_frame_without_it_starts_it_again() {
        let ctx = Context::default();
        let b = Some(Blink { half: 0.5, timeout: None });
        assert!(frame(&ctx, 1.0, 1, b));
        assert!(!frame(&ctx, 1.6, 1, b));
        // Not drawn (unfocused) for a frame.
        ctx.run_ui(RawInput { time: Some(1.7), ..Default::default() }, |_| {}).drop_without_applying_deltas();
        assert!(frame(&ctx, 1.8, 1, b), "back: on");
    }

    #[test]
    fn steady_when_the_system_says_so() {
        let ctx = Context::default();
        for t in [1.0, 1.6, 2.2, 2.7] {
            assert!(frame(&ctx, t, 1, None));
        }
    }
}
