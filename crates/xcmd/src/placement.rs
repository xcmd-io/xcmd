//! Remembering and restoring the main window's size and position.
//!
//! Geometry is stored in *physical* pixels (independent of xcmd's zoom
//! level) together with the scale factor it was saved at. On start-up the
//! saved rectangle is checked against the monitors that exist *now*:
//!
//! * Windows: the saved title bar must still be on a connected monitor,
//!   otherwise the window is centered on the primary monitor. Either way it
//!   is shrunk and moved to fit that monitor's work area (screen minus
//!   taskbar). This covers unplugged monitors and lowered resolutions.
//! * Elsewhere the window manager keeps windows on screen (macOS, most X11
//!   WMs; Wayland does not let apps position windows at all), so we only
//!   make sure the window is not larger than its monitor after it opens.

use eframe::egui::{self, Pos2, Vec2, ViewportBuilder, ViewportCommand};

/// A rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PxRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PxRect {
    fn right(&self) -> i32 {
        self.x + self.w
    }
    fn bottom(&self) -> i32 {
        self.y + self.h
    }
}

/// Saved window geometry (physical pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowGeometry {
    /// Outer rectangle (including title bar and borders).
    pub outer: PxRect,
    /// Size of the content area.
    pub inner_w: i32,
    pub inner_h: i32,
    /// Native scale factor when saved (1.0 = 96 DPI).
    pub scale: f32,
}

pub const MIN_W: i32 = 400;
pub const MIN_H: i32 = 260;
const MAX_DIM: i32 = 32_768;

impl WindowGeometry {
    pub fn is_plausible(&self) -> bool {
        let ok = |v: i32| (MIN_W.min(MIN_H)..=MAX_DIM).contains(&v);
        ok(self.outer.w)
            && ok(self.outer.h)
            && ok(self.inner_w)
            && ok(self.inner_h)
            && self.inner_w <= self.outer.w
            && self.inner_h <= self.outer.h
            && self.outer.x.abs() < MAX_DIM * 4
            && self.outer.y.abs() < MAX_DIM * 4
            && self.scale.is_finite()
            && (0.25..=8.0).contains(&self.scale)
    }

    /// `x,y,w,h,inner_w,inner_h,scale`
    pub fn to_setting(self) -> String {
        let o = self.outer;
        format!("{},{},{},{},{},{},{:.3}", o.x, o.y, o.w, o.h, self.inner_w, self.inner_h, self.scale)
    }

    pub fn parse(s: &str) -> Option<WindowGeometry> {
        let parts: Vec<&str> = s.split(',').map(str::trim).collect();
        if parts.len() != 7 {
            return None;
        }
        let n = |i: usize| parts[i].parse::<i32>().ok();
        let g = WindowGeometry {
            outer: PxRect { x: n(0)?, y: n(1)?, w: n(2)?, h: n(3)? },
            inner_w: n(4)?,
            inner_h: n(5)?,
            scale: parts[6].parse().ok()?,
        };
        g.is_plausible().then_some(g)
    }

    /// Current geometry of the root window, if it is in a normal state
    /// (not minimized, maximized or fullscreen) and its position is known.
    pub fn current(ctx: &egui::Context) -> Option<WindowGeometry> {
        let ppp = ctx.pixels_per_point();
        ctx.input(|i| {
            let v = i.viewport();
            if v.minimized == Some(true) || v.maximized == Some(true) || v.fullscreen == Some(true) {
                return None;
            }
            let (outer, inner) = (v.outer_rect?, v.inner_rect?);
            let g = WindowGeometry {
                outer: PxRect {
                    x: (outer.min.x * ppp).round() as i32,
                    y: (outer.min.y * ppp).round() as i32,
                    w: (outer.width() * ppp).round() as i32,
                    h: (outer.height() * ppp).round() as i32,
                },
                inner_w: (inner.width() * ppp).round() as i32,
                inner_h: (inner.height() * ppp).round() as i32,
                scale: v.native_pixels_per_point.unwrap_or(1.0),
            };
            // Windows reports minimized windows at about (-32000, -32000).
            (g.is_plausible() && g.outer.x > -30_000 && g.outer.y > -30_000).then_some(g)
        })
    }
}

/// Fits `outer` into the monitor work area `work`. If the window was on a
/// monitor (`on_screen`), it keeps its position as far as possible;
/// otherwise it is centered.
pub fn fit(outer: PxRect, work: PxRect, on_screen: bool) -> PxRect {
    let w = outer.w.min(work.w).max(1);
    let h = outer.h.min(work.h).max(1);
    let (x, y) = if on_screen {
        (outer.x.clamp(work.x, work.right() - w), outer.y.clamp(work.y, work.bottom() - h))
    } else {
        (work.x + (work.w - w) / 2, work.y + (work.h - h) / 2)
    };
    PxRect { x, y, w, h }
}

/// Where the window should open, after checking the saved geometry against
/// the current monitors. `None` = let the OS decide.
pub fn restored(saved: Option<WindowGeometry>) -> Option<WindowGeometry> {
    let saved = saved.filter(WindowGeometry::is_plausible)?;
    match monitor::work_area_for(saved.outer) {
        Some((work, on_screen)) => {
            let outer = fit(saved.outer, work, on_screen);
            // Shrink the content area by as much as the outer rect shrank.
            let inner_w = (saved.inner_w - (saved.outer.w - outer.w)).max(MIN_W.min(saved.inner_w));
            let inner_h = (saved.inner_h - (saved.outer.h - outer.h)).max(MIN_H.min(saved.inner_h));
            Some(WindowGeometry { outer, inner_w, inner_h, ..saved })
        }
        None => Some(saved),
    }
}

/// Applies restored geometry to the window builder. egui converts these
/// points back to pixels with the primary monitor's scale; if the window
/// ends up on a monitor with another scale, [`Restorer`] corrects it after
/// the first frame.
pub fn apply(builder: ViewportBuilder, geometry: Option<WindowGeometry>, maximized: bool) -> ViewportBuilder {
    let mut b = builder;
    if let Some(g) = geometry {
        let s = g.scale;
        b = b
            .with_position(Pos2::new(g.outer.x as f32 / s, g.outer.y as f32 / s))
            .with_inner_size(Vec2::new(g.inner_w as f32 / s, g.inner_h as f32 / s));
    }
    if maximized {
        b = b.with_maximized(true);
    }
    b
}

/// Runs once the window exists: fixes the geometry if the window opened
/// somewhere other than requested (different scale factor), and on systems
/// without a monitor check, keeps the window within its monitor's size.
pub struct Restorer {
    target: Option<WindowGeometry>,
    maximized: bool,
    frames: u32,
    done: bool,
}

impl Restorer {
    pub fn new(target: Option<WindowGeometry>, maximized: bool) -> Self {
        Restorer { target, maximized, frames: 0, done: false }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        if self.done {
            return;
        }
        self.frames += 1;
        let ppp = ctx.pixels_per_point();
        let (outer, inner, monitor) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.monitor_size)
        });
        let (Some(outer), Some(inner)) = (outer, inner) else {
            // Window info not available yet; give up after a few frames.
            self.done = self.frames > 10;
            return;
        };
        self.done = true;
        if self.maximized {
            return;
        }
        if let Some(t) = self.target {
            let want_pos = Pos2::new(t.outer.x as f32, t.outer.y as f32) / ppp;
            let want_inner = Vec2::new(t.inner_w as f32, t.inner_h as f32) / ppp;
            if (outer.min - want_pos).length() > 2.0 {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(want_pos));
            }
            if (inner.size() - want_inner).length() > 2.0 {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(want_inner));
            }
        }
        // Never larger than the monitor (all platforms).
        if let Some(m) = monitor {
            let chrome = outer.size() - inner.size();
            let max_inner = (m * 0.95 - chrome).max(Vec2::new(MIN_W as f32, MIN_H as f32) / ppp);
            if outer.width() > m.x || outer.height() > m.y {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(inner.size().min(max_inner)));
            }
        }
    }
}

#[cfg(windows)]
mod monitor {
    //! Monitor queries through the Win32 API (user32 is always linked).
    use super::PxRect;

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    type Handle = isize;
    const MONITOR_DEFAULTTONULL: u32 = 0;
    const MONITOR_DEFAULTTOPRIMARY: u32 = 1;
    /// DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: query real pixels, the
    /// same coordinate space winit uses.
    const PER_MONITOR_AWARE_V2: Handle = -4;

    #[link(name = "user32")]
    extern "system" {
        fn MonitorFromRect(rect: *const Rect, flags: u32) -> Handle;
        fn MonitorFromPoint(pt: Point, flags: u32) -> Handle;
        fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> i32;
        fn SetThreadDpiAwarenessContext(context: Handle) -> Handle;
    }

    /// Work area of the monitor showing the window's title bar, and whether
    /// such a monitor exists (otherwise: the primary monitor, `false`).
    pub fn work_area_for(outer: PxRect) -> Option<(PxRect, bool)> {
        // Only a strip at the top must be visible: that is where the
        // window is grabbed to move it.
        let title = Rect { left: outer.x, top: outer.y, right: outer.x + outer.w, bottom: outer.y + 32 };
        // SAFETY: plain Win32 calls with valid pointers to stack values; the
        // previous DPI awareness is restored before returning.
        unsafe {
            let previous = SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2);
            let mut monitor = MonitorFromRect(&title, MONITOR_DEFAULTTONULL);
            let on_screen = monitor != 0;
            if !on_screen {
                monitor = MonitorFromPoint(Point { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            }
            let mut info = MonitorInfo {
                cb_size: std::mem::size_of::<MonitorInfo>() as u32,
                rc_monitor: Rect { left: 0, top: 0, right: 0, bottom: 0 },
                rc_work: Rect { left: 0, top: 0, right: 0, bottom: 0 },
                dw_flags: 0,
            };
            let ok = monitor != 0 && GetMonitorInfoW(monitor, &mut info) != 0;
            if previous != 0 {
                SetThreadDpiAwarenessContext(previous);
            }
            if !ok {
                return None;
            }
            let w = &info.rc_work;
            Some((PxRect { x: w.left, y: w.top, w: w.right - w.left, h: w.bottom - w.top }, on_screen))
        }
    }
}

#[cfg(not(windows))]
mod monitor {
    use super::PxRect;

    /// No portable way to list monitors before the window exists; the
    /// window manager keeps windows on screen on these platforms.
    pub fn work_area_for(_outer: PxRect) -> Option<(PxRect, bool)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: PxRect = PxRect { x: 0, y: 0, w: 1920, h: 1040 };

    #[test]
    fn keeps_a_window_that_fits() {
        let r = PxRect { x: 100, y: 80, w: 1200, h: 760 };
        assert_eq!(fit(r, WORK, true), r);
    }

    #[test]
    fn pulls_a_partly_offscreen_window_back() {
        let r = PxRect { x: 1500, y: 900, w: 1200, h: 760 };
        assert_eq!(fit(r, WORK, true), PxRect { x: 720, y: 280, w: 1200, h: 760 });
    }

    #[test]
    fn shrinks_a_window_larger_than_the_screen() {
        // e.g. saved on a 4K monitor, now on 1080p
        let r = PxRect { x: 0, y: 0, w: 3000, h: 2000 };
        assert_eq!(fit(r, WORK, true), WORK);
    }

    #[test]
    fn centers_when_the_monitor_is_gone() {
        // e.g. was on a second monitor to the right that is now unplugged
        let r = PxRect { x: 2500, y: 100, w: 1200, h: 760 };
        assert_eq!(fit(r, WORK, false), PxRect { x: 360, y: 140, w: 1200, h: 760 });
        // work areas need not start at 0 (taskbar on the left/top)
        let work = PxRect { x: 60, y: 0, w: 1860, h: 1080 };
        assert_eq!(fit(r, work, false), PxRect { x: 390, y: 160, w: 1200, h: 760 });
    }

    #[test]
    fn setting_roundtrip_and_validation() {
        let g = WindowGeometry { outer: PxRect { x: -1920, y: 10, w: 1216, h: 799 }, inner_w: 1200, inner_h: 760, scale: 1.25 };
        assert_eq!(WindowGeometry::parse(&g.to_setting()), Some(g));
        assert_eq!(WindowGeometry::parse("1,2,3"), None);
        assert_eq!(WindowGeometry::parse("0,0,10,10,10,10,1"), None, "too small");
        assert_eq!(WindowGeometry::parse("0,0,800,600,900,600,1"), None, "inner wider than outer");
        assert_eq!(WindowGeometry::parse("0,0,800,600,780,560,NaN"), None);
    }
}
