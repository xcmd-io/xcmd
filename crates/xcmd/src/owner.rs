//! Keeps dialog windows above the main window, and only above it.
//!
//! egui can open extra OS windows, but it can't make one an *owned* window
//! of another. An owned window is how Windows does tool dialogs: it always
//! stays in front of its owner (but not in front of other programs), is
//! minimized and restored with it, and has no taskbar button. So on
//! Windows the dialog is made owned by the main window once it exists,
//! found by its title among this thread's windows. Elsewhere this does
//! nothing and dialogs are ordinary windows.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// The main window's native handle (an `HWND` on Windows).
pub fn native_handle(window: &impl HasWindowHandle) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Where the mouse pointer is, in physical pixels from the top left of
/// window `owner`'s client area. Asked directly, because while files are
/// dragged in from another program the window gets no mouse moves (Windows
/// only; elsewhere None).
pub fn cursor_pos(owner: Option<isize>) -> Option<(f32, f32)> {
    imp::cursor_pos(owner?)
}

/// What a drag-and-drop pointer shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DragCursor {
    Copy,
    Move,
    NoDrop,
}

/// Shows the system's own drag-and-drop pointer (the one Explorer uses:
/// an arrow with a plus, with a box, or a "no" sign). Windows only: there
/// winit has no such pointers, so this sets it directly, and must be called
/// every frame of the drag; returns false elsewhere (use egui's pointers).
pub fn set_drag_cursor(cursor: DragCursor) -> bool {
    imp::set_drag_cursor(cursor)
}

/// Makes every window of this thread titled `title` an owned window of
/// `owner`. Returns false if there is no such window (yet): call again on a
/// later frame. On other systems there is nothing to do, so it returns true.
pub fn set_owner(title: &str, owner: Option<isize>) -> bool {
    match owner {
        Some(owner) => imp::set_owner(title, owner),
        None => true,
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod imp {
    type Hwnd = isize;

    const GWLP_HWNDPARENT: i32 = -8;

    #[link(name = "user32")]
    extern "system" {
        fn EnumThreadWindows(thread: u32, f: unsafe extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, text: *mut u16, max: i32) -> i32;
        fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: isize) -> isize;
        fn GetCursorPos(point: *mut Point) -> i32;
        fn ScreenToClient(hwnd: Hwnd, point: *mut Point) -> i32;
        fn LoadCursorW(instance: isize, name: *const u16) -> isize;
        fn SetCursor(cursor: isize) -> isize;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn LoadLibraryW(name: *const u16) -> isize;
    }

    /// The drag pointers are resources of ole32.dll (what DoDragDrop shows):
    /// 1 "no", 2 move, 3 copy.
    pub fn set_drag_cursor(cursor: super::DragCursor) -> bool {
        use super::DragCursor;
        let id: usize = match cursor {
            DragCursor::NoDrop => 1,
            DragCursor::Move => 2,
            DragCursor::Copy => 3,
        };
        let dll: Vec<u16> = "ole32.dll\0".encode_utf16().collect();
        // SAFETY: `dll` is a NUL-terminated wide string; a small integer as
        // the name is how resources are loaded by number (MAKEINTRESOURCE).
        unsafe {
            let mut module = GetModuleHandleW(dll.as_ptr());
            if module == 0 {
                module = LoadLibraryW(dll.as_ptr());
            }
            if module == 0 {
                return false;
            }
            let handle = LoadCursorW(module, id as *const u16);
            if handle == 0 {
                return false;
            }
            SetCursor(handle);
        }
        true
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    pub fn cursor_pos(owner: Hwnd) -> Option<(f32, f32)> {
        let mut p = Point { x: 0, y: 0 };
        // SAFETY: `p` is a valid POINT for both calls; `owner` is a live window.
        let ok = unsafe { GetCursorPos(&mut p) != 0 && ScreenToClient(owner, &mut p) != 0 };
        ok.then_some((p.x as f32, p.y as f32))
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    struct Search {
        title: Vec<u16>,
        owner: Hwnd,
        found: bool,
    }

    unsafe extern "system" fn visit(hwnd: Hwnd, lparam: isize) -> i32 {
        // SAFETY: `lparam` is the `&mut Search` passed to EnumThreadWindows
        // below, alive for the whole enumeration.
        let s = unsafe { &mut *(lparam as *mut Search) };
        let mut buf = [0u16; 512];
        // SAFETY: the buffer is valid for `buf.len()` characters.
        let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if hwnd != s.owner && n > 0 && buf[..n as usize] == s.title[..] {
            s.found = true;
            // SAFETY: `hwnd` is a window of this thread, `owner` a live window.
            unsafe {
                if GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT) != s.owner {
                    SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, s.owner);
                }
            }
        }
        1 // keep going: several dialogs may share a title
    }

    pub fn set_owner(title: &str, owner: Hwnd) -> bool {
        let mut s = Search { title: title.encode_utf16().collect(), owner, found: false };
        // SAFETY: `visit` only uses `s` during this call.
        unsafe { EnumThreadWindows(GetCurrentThreadId(), visit, &mut s as *mut Search as isize) };
        s.found
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
mod imp {
    pub fn set_owner(_title: &str, _owner: isize) -> bool {
        true
    }

    pub fn cursor_pos(_owner: isize) -> Option<(f32, f32)> {
        None
    }

    pub fn set_drag_cursor(_cursor: super::DragCursor) -> bool {
        false
    }
}
