//! The system's accessibility settings that change how xcmd paints: a
//! contrast theme (Windows High Contrast), a plain wish for more contrast
//! (macOS, Linux), and turned-off animations ("reduce motion"). Read once into a cache by [`refresh`], so the
//! per-frame questions cost nothing, and read again when Windows says
//! they changed ([`watch`]) or when xcmd gets the focus back.
//!
//! Where they come from:
//! - Windows: both, from `SystemParametersInfoW`; changes come as window
//!   messages to the main window.
//! - macOS: reduce motion and Increase contrast, from `NSWorkspace`; read
//!   again when xcmd gets the focus back (they're changed in System
//!   Settings).
//! - Linux and the BSDs: from the desktop portal's settings: reduce motion
//!   (`org.freedesktop.appearance` `reduced-motion`, or on older portals
//!   GNOME's `enable-animations`) and more contrast (`contrast`), read and
//!   then followed on a thread of its own, as D-Bus answers take a moment.
//!
//! Contrast themes are Windows only; elsewhere "more contrast" is a yes or
//! no with no colors behind it, and xcmd works out its own (see
//! `Theme::with_more_contrast`). Tests never read the real system: each test
//! thread starts with both off and can set them ([`set_for_test`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use eframe::egui::Color32;

/// The colors of a contrast theme: the eight that Settings › Accessibility ›
/// Contrast themes lets users edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contrast {
    /// Background.
    pub window: Color32,
    /// Text.
    pub window_text: Color32,
    /// Selected text: its background, and the text.
    pub highlight: Color32,
    pub highlight_text: Color32,
    /// Buttons: background and text.
    pub button_face: Color32,
    pub button_text: Color32,
    /// Inactive (disabled) text.
    pub gray_text: Color32,
    /// Hyperlinks.
    pub hot_light: Color32,
}

static REDUCE_MOTION: AtomicBool = AtomicBool::new(false);
static MORE_CONTRAST: AtomicBool = AtomicBool::new(false);
static CONTRAST: Mutex<Option<Contrast>> = Mutex::new(None);
/// Windows said a setting changed; [`refresh`] hasn't run since.
static CHANGED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static TEST: std::cell::Cell<(bool, Option<Contrast>)> = const { std::cell::Cell::new((false, None)) };
    static TEST_MORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The contrast theme's colors, while one is on.
#[cfg(not(test))]
pub fn high_contrast() -> Option<Contrast> {
    *CONTRAST.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub fn high_contrast() -> Option<Contrast> {
    TEST.with(|t| t.get().1)
}

/// Whether animations are turned off.
#[cfg(not(test))]
pub fn reduce_motion() -> bool {
    REDUCE_MOTION.load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn reduce_motion() -> bool {
    TEST.with(|t| t.get().0)
}

/// Whether the system asks for more contrast (macOS Increase contrast, the
/// portal's `contrast` on Linux; never on Windows, whose answer is a
/// contrast theme).
#[cfg(not(test))]
pub fn more_contrast() -> bool {
    MORE_CONTRAST.load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn more_contrast() -> bool {
    TEST_MORE.with(|t| t.get())
}

/// An animation's duration: `seconds`, or none when animations are off
/// (egui then goes to the target at once).
pub fn motion(seconds: f32) -> f32 {
    if reduce_motion() { 0.0 } else { seconds }
}

/// How often to redraw for a spinner: often enough to turn smoothly, or,
/// when it holds still, just enough for the counts beside it.
pub fn spinner_frame() -> std::time::Duration {
    std::time::Duration::from_millis(if reduce_motion() { 250 } else { 33 })
}

/// For tests: this thread's settings.
#[cfg(test)]
pub fn set_for_test(reduce_motion: bool, contrast: Option<Contrast>) {
    TEST.with(|t| t.set((reduce_motion, contrast)));
}

/// For tests: whether this thread's system asks for more contrast.
#[cfg(test)]
pub fn set_more_contrast_for_test(more: bool) {
    TEST_MORE.with(|t| t.set(more));
}

/// Reads the settings again. True when they differ from before.
pub fn refresh() -> bool {
    CHANGED.store(false, Ordering::Relaxed);
    let motion = imp::reduce_motion();
    let more = imp::more_contrast();
    let contrast = imp::high_contrast();
    let was_motion = REDUCE_MOTION.swap(motion, Ordering::Relaxed);
    let was_more = MORE_CONTRAST.swap(more, Ordering::Relaxed);
    let mut cached = CONTRAST.lock().unwrap_or_else(|e| e.into_inner());
    let changed = was_motion != motion || was_more != more || *cached != contrast;
    *cached = contrast;
    changed
}

/// Whether Windows said a setting changed since the last [`refresh`].
pub fn changed() -> bool {
    CHANGED.load(Ordering::Relaxed)
}

/// Follows changes to the settings: then [`changed`] is true and egui is
/// asked to repaint. On Windows it listens on the main window (`hwnd`,
/// once it is known); on Linux, to the desktop portal. Call it every frame
/// on the UI thread; it starts once and then does nothing.
pub fn watch(ctx: &eframe::egui::Context, hwnd: Option<isize>) {
    imp::watch(ctx, hwnd);
}

/// The settings changed elsewhere than on the UI thread (the portal's
/// thread): mark it, and wake the UI.
#[allow(dead_code)]
fn changed_elsewhere(ctx: Option<&eframe::egui::Context>) {
    CHANGED.store(true, Ordering::Relaxed);
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::OnceLock;

    use eframe::egui::{self, Color32};

    use super::Contrast;

    type Hwnd = isize;

    #[repr(C)]
    struct HighContrastW {
        size: u32,
        flags: u32,
        default_scheme: *mut u16,
    }

    const SPI_GETHIGHCONTRAST: u32 = 0x0042;
    const SPI_SETHIGHCONTRAST: u32 = 0x0043;
    const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    const SPI_SETCLIENTAREAANIMATION: u32 = 0x1043;
    const HCF_HIGHCONTRASTON: u32 = 0x1;

    const COLOR_WINDOW: i32 = 5;
    const COLOR_WINDOWTEXT: i32 = 8;
    const COLOR_HIGHLIGHT: i32 = 13;
    const COLOR_HIGHLIGHTTEXT: i32 = 14;
    const COLOR_BTNFACE: i32 = 15;
    const COLOR_GRAYTEXT: i32 = 17;
    const COLOR_BTNTEXT: i32 = 18;
    const COLOR_HOTLIGHT: i32 = 26;

    const GWLP_WNDPROC: i32 = -4;
    const WM_SYSCOLORCHANGE: u32 = 0x0015;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const WM_THEMECHANGED: u32 = 0x031A;

    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, ini: u32) -> i32;
        fn GetSysColor(index: i32) -> u32;
        fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: isize) -> isize;
        fn CallWindowProcW(prev: isize, hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    }

    pub fn reduce_motion() -> bool {
        let mut on: i32 = 1;
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to `value`.
        let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, std::ptr::addr_of_mut!(on).cast(), 0) } != 0;
        ok && on == 0
    }

    pub fn more_contrast() -> bool {
        false
    }

    pub fn high_contrast() -> Option<Contrast> {
        let mut hc = HighContrastW { size: std::mem::size_of::<HighContrastW>() as u32, flags: 0, default_scheme: std::ptr::null_mut() };
        // SAFETY: SPI_GETHIGHCONTRAST fills the HIGHCONTRASTW whose size is
        // given in `size` (as both `param` and the struct's own field).
        let ok = unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.size, std::ptr::addr_of_mut!(hc).cast(), 0) } != 0;
        if !ok || hc.flags & HCF_HIGHCONTRASTON == 0 {
            return None;
        }
        let color = |index: i32| {
            // SAFETY: Takes a color index; returns a COLORREF (0x00BBGGRR).
            let c = unsafe { GetSysColor(index) };
            Color32::from_rgb(c as u8, (c >> 8) as u8, (c >> 16) as u8)
        };
        Some(Contrast {
            window: color(COLOR_WINDOW),
            window_text: color(COLOR_WINDOWTEXT),
            highlight: color(COLOR_HIGHLIGHT),
            highlight_text: color(COLOR_HIGHLIGHTTEXT),
            button_face: color(COLOR_BTNFACE),
            button_text: color(COLOR_BTNTEXT),
            gray_text: color(COLOR_GRAYTEXT),
            hot_light: color(COLOR_HOTLIGHT),
        })
    }

    static WATCHING: AtomicBool = AtomicBool::new(false);
    /// The window procedure that was there before ours (winit's).
    static PREVIOUS: AtomicIsize = AtomicIsize::new(0);
    static CTX: OnceLock<egui::Context> = OnceLock::new();

    pub fn watch(ctx: &egui::Context, hwnd: Option<Hwnd>) {
        let Some(hwnd) = hwnd else { return };
        if WATCHING.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = CTX.set(ctx.clone());
        // SAFETY: `hwnd` is the main window, on this (its) thread. Ours
        // passes every message on to the procedure it replaces.
        unsafe {
            let ours = window_proc as unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;
            let previous = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ours as usize as isize);
            if previous == 0 {
                WATCHING.store(false, Ordering::Release);
                return;
            }
            PREVIOUS.store(previous, Ordering::Release);
        }
    }

    unsafe extern "system" fn window_proc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
        let ours = match msg {
            WM_SYSCOLORCHANGE | WM_THEMECHANGED => true,
            WM_SETTINGCHANGE => matches!(wparam as u32, SPI_SETHIGHCONTRAST | SPI_SETCLIENTAREAANIMATION),
            _ => false,
        };
        if ours {
            super::changed_elsewhere(CTX.get());
        }
        let previous = PREVIOUS.load(Ordering::Acquire);
        // SAFETY: `previous` is the window's own procedure from before ours
        // (or, should a message come before it was stored, the default).
        unsafe {
            if previous == 0 {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            } else {
                CallWindowProcW(previous, hwnd, msg, wparam, lparam)
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_app_kit::NSWorkspace;

    use super::Contrast;

    /// "Reduce motion" in System Settings › Accessibility › Display.
    pub fn reduce_motion() -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }

    /// "Increase contrast", in the same place.
    pub fn more_contrast() -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldIncreaseContrast()
    }

    pub fn high_contrast() -> Option<Contrast> {
        None
    }

    /// Nothing to watch: changes are made in System Settings, so they are
    /// read again when xcmd gets the focus back.
    pub fn watch(_ctx: &eframe::egui::Context, _hwnd: Option<isize>) {}
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    use eframe::egui;
    use futures_lite::StreamExt;
    use zbus::{Connection, OwnedVariant, Proxy, Variant};

    use super::Contrast;

    const APPEARANCE: &str = "org.freedesktop.appearance";
    const REDUCED_MOTION: &str = "reduced-motion";
    const CONTRAST: &str = "contrast";
    const GNOME: &str = "org.gnome.desktop.interface";
    const ENABLE_ANIMATIONS: &str = "enable-animations";

    /// What the portal said last (false until it has answered).
    static REDUCED: AtomicBool = AtomicBool::new(false);
    static MORE: AtomicBool = AtomicBool::new(false);
    static STARTED: AtomicBool = AtomicBool::new(false);
    static CTX: OnceLock<egui::Context> = OnceLock::new();

    pub fn reduce_motion() -> bool {
        start();
        REDUCED.load(Ordering::Relaxed)
    }

    pub fn more_contrast() -> bool {
        start();
        MORE.load(Ordering::Relaxed)
    }

    pub fn high_contrast() -> Option<Contrast> {
        None
    }

    pub fn watch(ctx: &egui::Context, _hwnd: Option<isize>) {
        if CTX.get().is_none() {
            let _ = CTX.set(ctx.clone());
        }
        start();
    }

    /// Starts the thread that asks the portal and follows its changes.
    fn start() {
        if STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = std::thread::Builder::new().name("xcmd-portal-settings".into()).spawn(|| zbus::block_on(follow()));
    }

    fn set(flag: &AtomicBool, on: bool) {
        if flag.swap(on, Ordering::Relaxed) != on {
            super::changed_elsewhere(CTX.get());
        }
    }

    /// Reads the settings, then follows them until the session ends. Without a
    /// session bus or a portal it gives up quietly: motion stays on.
    async fn follow() {
        let Ok(conn) = Connection::session().await else { return };
        let Ok(proxy) = Proxy::new(&conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings").await
        else {
            return;
        };
        // The portal's own key (xdg-desktop-portal 1.21 and later), or
        // GNOME's from before it.
        let own = read(&proxy, APPEARANCE, REDUCED_MOTION).await.and_then(|v| reduced_motion(&v));
        match own {
            Some(reduced) => set(&REDUCED, reduced),
            None => {
                if let Some(reduced) = read(&proxy, GNOME, ENABLE_ANIMATIONS).await.and_then(|v| animations_off(&v)) {
                    set(&REDUCED, reduced);
                }
            }
        }
        if let Some(more) = read(&proxy, APPEARANCE, CONTRAST).await.and_then(|v| more_contrast_value(&v)) {
            set(&MORE, more);
        }
        let Ok(mut signals) = proxy.receive_signal("SettingChanged").await else { return };
        while let Some(msg) = signals.next().await {
            let Ok((namespace, key, value)) = msg.body().deserialize::<(String, String, OwnedVariant)>() else { continue };
            let (flag, on) = match (namespace.as_str(), key.as_str()) {
                (APPEARANCE, REDUCED_MOTION) => (&REDUCED, reduced_motion(&value)),
                (GNOME, ENABLE_ANIMATIONS) if own.is_none() => (&REDUCED, animations_off(&value)),
                (APPEARANCE, CONTRAST) => (&MORE, more_contrast_value(&value)),
                _ => continue,
            };
            if let Some(on) = on {
                set(flag, on);
            }
        }
    }

    /// A setting's value: `ReadOne` (version 2), or `Read`, whose answer
    /// older portals wrap in one variant too many.
    async fn read(proxy: &Proxy<'_>, namespace: &str, key: &str) -> Option<OwnedVariant> {
        match proxy.call::<_, _, OwnedVariant>("ReadOne", &(namespace, key)).await {
            Ok(value) => Some(value),
            Err(_) => proxy.call::<_, _, OwnedVariant>("Read", &(namespace, key)).await.ok(),
        }
    }

    fn unwrap<'v, 'a>(v: &'v Variant<'a>) -> &'v Variant<'a> {
        match v {
            Variant::Variant(inner) => unwrap(inner),
            v => v,
        }
    }

    /// `reduced-motion`: 1 asks for less motion; 0 and anything unknown don't.
    pub(super) fn reduced_motion(v: &Variant<'_>) -> Option<bool> {
        match unwrap(v) {
            Variant::U32(n) => Some(*n == 1),
            _ => None,
        }
    }

    /// `contrast`: 1 asks for more; 0 and anything unknown don't.
    pub(super) fn more_contrast_value(v: &Variant<'_>) -> Option<bool> {
        reduced_motion(v)
    }

    /// GNOME's `enable-animations`: off asks for less motion.
    pub(super) fn animations_off(v: &Variant<'_>) -> Option<bool> {
        match unwrap(v) {
            Variant::Bool(on) => Some(!on),
            _ => None,
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
mod imp {
    use super::Contrast;

    pub fn reduce_motion() -> bool {
        false
    }

    pub fn more_contrast() -> bool {
        false
    }

    pub fn high_contrast() -> Option<Contrast> {
        None
    }

    pub fn watch(_ctx: &eframe::egui::Context, _hwnd: Option<isize>) {}
}

/// The contrast themes that come with Windows 11, for tests.
#[cfg(test)]
pub mod stock {
    use super::Contrast;
    use eframe::egui::Color32;

    const fn c(rgb: u32) -> Color32 {
        Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
    }

    pub const AQUATIC: Contrast = Contrast {
        window: c(0x202020), window_text: c(0xffffff), highlight: c(0x8ee3f0), highlight_text: c(0x263b50),
        button_face: c(0x202020), button_text: c(0xffffff), gray_text: c(0xa6a6a6), hot_light: c(0x75e9fc),
    };
    pub const DESERT: Contrast = Contrast {
        window: c(0xfffaef), window_text: c(0x3d3d3d), highlight: c(0x903909), highlight_text: c(0xfff5e3),
        button_face: c(0xfffaef), button_text: c(0x3d3d3d), gray_text: c(0x676767), hot_light: c(0x1c5e75),
    };
    pub const DUSK: Contrast = Contrast {
        window: c(0x2d3236), window_text: c(0xffffff), highlight: c(0xa1bfde), highlight_text: c(0x212d3b),
        button_face: c(0x2d3236), button_text: c(0xb6f6f0), gray_text: c(0xa6a6a6), hot_light: c(0x70ebde),
    };
    pub const NIGHT_SKY: Contrast = Contrast {
        window: c(0x000000), window_text: c(0xffffff), highlight: c(0xd6b4fd), highlight_text: c(0x2b2b2b),
        button_face: c(0x000000), button_text: c(0xffee32), gray_text: c(0xa6a6a6), hot_light: c(0x8080ff),
    };
    pub const ALL: [Contrast; 4] = [AQUATIC, DESERT, DUSK, NIGHT_SKY];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_is_none_only_when_reduced() {
        set_for_test(false, None);
        assert_eq!(motion(0.12), 0.12);
        assert_eq!(spinner_frame().as_millis(), 33);
        set_for_test(true, None);
        assert_eq!(motion(0.12), 0.0);
        assert_eq!(spinner_frame().as_millis(), 250);
        set_for_test(false, None);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    #[test]
    fn portal_values() {
        use zbus::Variant;
        assert_eq!(imp::reduced_motion(&Variant::U32(1)), Some(true));
        assert_eq!(imp::reduced_motion(&Variant::U32(0)), Some(false));
        assert_eq!(imp::reduced_motion(&Variant::U32(7)), Some(false), "unknown: no preference");
        assert_eq!(imp::reduced_motion(&Variant::Variant(Box::new(Variant::U32(1)))), Some(true), "Read's extra wrapping");
        assert_eq!(imp::reduced_motion(&Variant::Bool(true)), None);
        assert_eq!(imp::animations_off(&Variant::Bool(false)), Some(true));
        assert_eq!(imp::animations_off(&Variant::Bool(true)), Some(false));
        assert_eq!(imp::animations_off(&Variant::U32(1)), None);
        assert_eq!(imp::more_contrast_value(&Variant::U32(1)), Some(true));
        assert_eq!(imp::more_contrast_value(&Variant::U32(0)), Some(false));
    }

    #[test]
    fn tests_start_with_both_off() {
        assert!(!reduce_motion());
        assert!(!more_contrast());
        assert_eq!(high_contrast(), None);
    }
}
