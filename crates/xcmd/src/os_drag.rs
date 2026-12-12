//! Handing items to other programs and taking them from them: dragging
//! out of xcmd (into Explorer, the desktop, an e-mail…) and the clipboard
//! (Ctrl+C, Ctrl+X and Ctrl+V with Explorer). Dragging out works on
//! Windows and macOS (`os_drag_mac.rs`); the clipboard elsewhere is in
//! `os_clip.rs`.
//!
//! When items dragged inside xcmd leave its window, the drag is handed to
//! Windows: the shell builds the same data object Explorer itself would
//! (`SHCreateDataObject`), so every program that accepts files from
//! Explorer accepts them, and `SHDoDragDrop` runs the drag with the
//! system's pointers and drop feedback until the mouse button is released.
//! The data object asks for a copy unless the user holds Shift (a move),
//! the same rule as inside xcmd. Whatever was done at the target (copy,
//! move), the target program does it.

/// What came of a drag into another program.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// Nothing dropped (cancelled with Escape, or no taker).
    None,
    Copied,
    /// Moved (or possibly moved: the source folder should be read again).
    Moved,
    /// Handed to the system, which goes on with it (macOS): how it ended
    /// comes later from [`drag_finished`].
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Started,
}

/// Hands a drag of `paths` (full paths of local items, all in one folder)
/// to the system and waits for it to end. `window`: the main window's
/// handle (unused on macOS). None where this is not supported (Linux, or
/// the items couldn't be described to the system).
pub fn drag_out(window: Option<isize>, paths: &[String]) -> Option<Outcome> {
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        mac::drag_out(paths)
    }
    #[cfg(not(target_os = "macos"))]
    imp::drag_out(window?, paths)
}

/// How a drag that was [`Outcome::Started`] ended, once it has (macOS);
/// None while it goes on, and always elsewhere.
pub fn drag_finished() -> Option<Outcome> {
    #[cfg(target_os = "macos")]
    return mac::finished();
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(target_os = "macos")]
#[path = "os_drag_mac.rs"]
mod mac;

/// Puts `paths` (full paths of local items, all in one folder) on the
/// clipboard as files, the way Explorer (Finder, file managers) does:
/// pasted into Explorer (or back into xcmd) they are copied, or with `cut`
/// moved. On Windows and macOS (and Wayland with data-control) they stay on
/// it after xcmd quits. False if that isn't possible.
pub fn set_clipboard(paths: &[String], cut: bool) -> bool {
    imp::set_clipboard(paths, cut)
}

/// The files on the clipboard (copied or cut in Explorer, Finder, a file
/// manager or xcmd), and whether they were cut (to be moved). None if
/// there are none.
pub fn clipboard_files() -> Option<(Vec<String>, bool)> {
    imp::clipboard_files()
}

/// After cut files were pasted, as Explorer does: the clipboard is emptied,
/// if it still holds those files.
pub fn clear_clipboard_if(paths: &[String]) {
    if clipboard_files().is_some_and(|(p, _)| p == paths) {
        imp::clear_clipboard();
    }
}

/// Ctrl+V or Shift+Insert (macOS: Cmd+V, Cmd+Option+V) was pressed since
/// the last frame. egui reports a paste only when the clipboard holds
/// text, never when it holds files only, so on Windows and macOS the keys
/// are looked at directly. False elsewhere: on Linux file managers put the
/// paths as text too, and the paste is seen as egui's Paste event.
pub fn paste_pressed() -> bool {
    imp::paste_pressed()
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod imp {
    use std::ffi::c_void;
    use std::ptr::null_mut;

    use super::Outcome;

    type Hresult = i32;
    type Pidl = *mut c_void;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// {0000010e-0000-0000-C000-000000000046}
    const IID_IDATAOBJECT: Guid =
        Guid { data1: 0x0000_010e, data2: 0, data3: 0, data4: [0xc0, 0, 0, 0, 0, 0, 0, 0x46] };

    #[repr(C)]
    struct FormatEtc {
        cf_format: u16,
        ptd: *mut c_void,
        aspect: u32,
        lindex: i32,
        tymed: u32,
    }

    #[repr(C)]
    struct StgMedium {
        tymed: u32,
        hglobal: *mut c_void,
        unk_for_release: *mut c_void,
    }

    /// The start of IDataObject's table of methods (IUnknown first).
    #[repr(C)]
    struct DataObjectVtbl {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(this: *mut c_void) -> u32,
        get_data: unsafe extern "system" fn(this: *mut c_void, format: *const FormatEtc, medium: *mut StgMedium) -> Hresult,
        get_data_here: usize,
        query_get_data: usize,
        get_canonical_format_etc: usize,
        set_data: unsafe extern "system" fn(
            this: *mut c_void,
            format: *const FormatEtc,
            medium: *const StgMedium,
            release: i32,
        ) -> Hresult,
    }

    const DROPEFFECT_COPY: u32 = 1;
    const DROPEFFECT_MOVE: u32 = 2;
    const DVASPECT_CONTENT: u32 = 1;
    const TYMED_HGLOBAL: u32 = 1;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const WM_LBUTTONUP: u32 = 0x0202;

    #[link(name = "shell32")]
    extern "system" {
        fn SHParseDisplayName(name: *const u16, bc: *mut c_void, pidl: *mut Pidl, sfgao_in: u32, sfgao_out: *mut u32) -> Hresult;
        fn SHCreateDataObject(
            folder: Pidl,
            count: u32,
            items: *const Pidl,
            inner: *mut c_void,
            riid: *const Guid,
            out: *mut *mut c_void,
        ) -> Hresult;
        fn SHDoDragDrop(hwnd: isize, data: *mut c_void, source: *mut c_void, effects: u32, effect: *mut u32) -> Hresult;
        fn ILFindLastID(pidl: Pidl) -> Pidl;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(p: *mut c_void);
        fn OleSetClipboard(data: *mut c_void) -> Hresult;
        fn OleFlushClipboard() -> Hresult;
        fn OleGetClipboard(data: *mut *mut c_void) -> Hresult;
        fn ReleaseStgMedium(medium: *mut StgMedium);
    }

    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(drop: *mut c_void, index: u32, buf: *mut u16, len: u32) -> u32;
    }

    const CF_HDROP: u16 = 15;
    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12;
    const VK_INSERT: i32 = 0x2D;
    const VK_V: i32 = 0x56;

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn GetAsyncKeyState(key: i32) -> i16;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(h: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h: *mut c_void) -> i32;
        fn GlobalFree(h: *mut c_void) -> *mut c_void;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Item ID lists, freed when dropped.
    struct Pidls(Vec<Pidl>);

    impl Drop for Pidls {
        fn drop(&mut self) {
            for p in &self.0 {
                // SAFETY: each was allocated by SHParseDisplayName.
                unsafe { CoTaskMemFree(*p) };
            }
        }
    }

    fn parse(path: &str) -> Option<Pidl> {
        let mut pidl = null_mut();
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; `pidl` receives an allocation we free.
        let hr = unsafe { SHParseDisplayName(name.as_ptr(), null_mut(), &mut pidl, 0, null_mut()) };
        (hr >= 0 && !pidl.is_null()).then_some(pidl)
    }

    /// The shell's data object for `paths` (all in one folder), as Explorer
    /// makes it; the caller releases it.
    fn data_object(paths: &[String]) -> Option<*mut c_void> {
        let first = paths.first()?;
        let folder = std::path::Path::new(first).parent()?.to_string_lossy().into_owned();
        let mut owned = Pidls(Vec::new());
        let folder_pidl = parse(&folder)?;
        owned.0.push(folder_pidl);
        let mut children = Vec::new();
        for p in paths {
            let full = parse(p)?;
            owned.0.push(full);
            // SAFETY: `full` is a valid absolute ID list; the last item of it
            // is the item relative to its folder (it points into `full`).
            children.push(unsafe { ILFindLastID(full) });
        }

        let mut data: *mut c_void = null_mut();
        // SAFETY: the ID lists are valid for the call (the data object keeps
        // copies of them); `data` receives an IDataObject the caller releases.
        let hr = unsafe {
            SHCreateDataObject(folder_pidl, children.len() as u32, children.as_ptr(), null_mut(), &IID_IDATAOBJECT, &mut data)
        };
        (hr >= 0 && !data.is_null()).then_some(data)
    }

    fn vtbl<'a>(data: *mut c_void) -> &'a DataObjectVtbl {
        // SAFETY: `data` is a live COM object; its first field is the vtable.
        unsafe { &**(data as *mut *const DataObjectVtbl) }
    }

    pub fn drag_out(window: isize, paths: &[String]) -> Option<Outcome> {
        let data = data_object(paths)?;
        let vtbl = vtbl(data);
        set_effect(data, vtbl, DROPEFFECT_COPY);

        let mut effect = 0u32;
        // SAFETY: `data` is a live IDataObject; a null drop source asks the
        // shell for its default one. This runs the drag until it ends.
        let hr = unsafe { SHDoDragDrop(window, data, null_mut(), DROPEFFECT_COPY | DROPEFFECT_MOVE, &mut effect) };
        // SAFETY: we own one reference to `data`.
        unsafe { (vtbl.release)(data) };
        // The button was released inside the system's drag loop, so the
        // window never heard of it: tell it, or it would think the button is
        // still held.
        let (x, y) = crate::owner::cursor_pos(Some(window)).unwrap_or((0.0, 0.0));
        let lparam = (((y as i32 as i16 as u16) as isize) << 16) | ((x as i32 as i16 as u16) as isize);
        // SAFETY: posting a message to our own live window.
        unsafe { PostMessageW(window, WM_LBUTTONUP, 0, lparam) };
        if hr < 0 {
            return Some(Outcome::None);
        }
        Some(if effect & DROPEFFECT_MOVE != 0 {
            Outcome::Moved
        } else if effect & DROPEFFECT_COPY != 0 {
            Outcome::Copied
        } else {
            // An "optimized" move (the target moved the files itself) also
            // ends with no effect; the caller reads the folder again anyway.
            Outcome::None
        })
    }

    /// Sets "Preferred DropEffect": copy (targets then copy unless the user
    /// holds Shift, whatever drives the items are on), or move, which is
    /// how Explorer marks files cut to the clipboard.
    fn set_effect(data: *mut c_void, vtbl: &DataObjectVtbl, effect: u32) {
        // SAFETY: a NUL-terminated name.
        let cf = unsafe { RegisterClipboardFormatW(wide("Preferred DropEffect").as_ptr()) };
        if cf == 0 {
            return;
        }
        // SAFETY: a 4-byte block holding one DWORD, handed to the data
        // object (which frees it, as `release` is TRUE) or freed here.
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, 4);
            if h.is_null() {
                return;
            }
            let p = GlobalLock(h) as *mut u32;
            if p.is_null() {
                GlobalFree(h);
                return;
            }
            *p = effect;
            GlobalUnlock(h);
            let format = FormatEtc { cf_format: cf as u16, ptd: null_mut(), aspect: DVASPECT_CONTENT, lindex: -1, tymed: TYMED_HGLOBAL };
            let medium = StgMedium { tymed: TYMED_HGLOBAL, hglobal: h, unk_for_release: null_mut() };
            if (vtbl.set_data)(data, &format, &medium, 1) < 0 {
                GlobalFree(h);
            }
        }
    }

    pub fn set_clipboard(paths: &[String], cut: bool) -> bool {
        let Some(data) = data_object(paths) else { return false };
        let vtbl = vtbl(data);
        set_effect(data, vtbl, if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY });
        // SAFETY: `data` is a live IDataObject; the clipboard takes its own
        // reference. Flushing renders it, so it outlives xcmd.
        let ok = unsafe { OleSetClipboard(data) } >= 0;
        if ok {
            unsafe { OleFlushClipboard() };
        }
        // SAFETY: we own one reference to `data`.
        unsafe { (vtbl.release)(data) };
        ok
    }

    pub fn clipboard_files() -> Option<(Vec<String>, bool)> {
        let mut data = null_mut();
        // SAFETY: `data` receives a reference we release below.
        if unsafe { OleGetClipboard(&mut data) } < 0 || data.is_null() {
            return None;
        }
        let vtbl = vtbl(data);
        let paths = dropped_files(data, vtbl);
        // Explorer marks cut files with "move" alone; copied ones also
        // allow copying.
        let cut = preferred_effect(data, vtbl).is_some_and(|e| e & DROPEFFECT_MOVE != 0 && e & DROPEFFECT_COPY == 0);
        // SAFETY: we own one reference to `data`.
        unsafe { (vtbl.release)(data) };
        paths.filter(|p| !p.is_empty()).map(|p| (p, cut))
    }

    /// The files of a data object (its CF_HDROP).
    fn dropped_files(data: *mut c_void, vtbl: &DataObjectVtbl) -> Option<Vec<String>> {
        let format = FormatEtc { cf_format: CF_HDROP, ptd: null_mut(), aspect: DVASPECT_CONTENT, lindex: -1, tymed: TYMED_HGLOBAL };
        let mut medium = StgMedium { tymed: 0, hglobal: null_mut(), unk_for_release: null_mut() };
        // SAFETY: `medium` is filled in by the call and released below.
        if unsafe { (vtbl.get_data)(data, &format, &mut medium) } < 0 {
            return None;
        }
        let drop = medium.hglobal;
        // SAFETY: `drop` is an HDROP; u32::MAX asks for the count, a null
        // buffer for a name's length.
        let count = unsafe { DragQueryFileW(drop, u32::MAX, null_mut(), 0) };
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = unsafe { DragQueryFileW(drop, i, null_mut(), 0) } as usize;
            let mut buf = vec![0u16; len + 1];
            // SAFETY: the buffer holds the name and its NUL.
            let got = unsafe { DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32) } as usize;
            paths.push(String::from_utf16_lossy(&buf[..got.min(len)]));
        }
        // SAFETY: releases what GetData handed us.
        unsafe { ReleaseStgMedium(&mut medium) };
        Some(paths)
    }

    /// The data object's "Preferred DropEffect", if it has one.
    fn preferred_effect(data: *mut c_void, vtbl: &DataObjectVtbl) -> Option<u32> {
        // SAFETY: a NUL-terminated name.
        let cf = unsafe { RegisterClipboardFormatW(wide("Preferred DropEffect").as_ptr()) };
        if cf == 0 {
            return None;
        }
        let format = FormatEtc { cf_format: cf as u16, ptd: null_mut(), aspect: DVASPECT_CONTENT, lindex: -1, tymed: TYMED_HGLOBAL };
        let mut medium = StgMedium { tymed: 0, hglobal: null_mut(), unk_for_release: null_mut() };
        // SAFETY: as in `dropped_files`; the block holds one DWORD.
        unsafe {
            if (vtbl.get_data)(data, &format, &mut medium) < 0 {
                return None;
            }
            let p = GlobalLock(medium.hglobal) as *const u32;
            let effect = (!p.is_null()).then(|| *p);
            if !p.is_null() {
                GlobalUnlock(medium.hglobal);
            }
            ReleaseStgMedium(&mut medium);
            effect
        }
    }

    pub fn clear_clipboard() {
        // SAFETY: null empties the clipboard.
        unsafe { OleSetClipboard(null_mut()) };
    }

    pub fn paste_pressed() -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};
        static WAS: AtomicBool = AtomicBool::new(false);
        // SAFETY: plain calls.
        let down = |key| unsafe { GetAsyncKeyState(key) } as u16 & 0x8000 != 0;
        let now = (down(VK_CONTROL) && !down(VK_MENU) && !down(VK_SHIFT) && down(VK_V))
            || (down(VK_SHIFT) && !down(VK_CONTROL) && down(VK_INSERT));
        // Always remembered, so the next press is seen as a new one.
        let was = WAS.swap(now, Ordering::Relaxed);
        now && !was
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
mod imp {
    #[cfg(not(target_os = "macos"))]
    pub fn drag_out(_window: isize, _paths: &[String]) -> Option<super::Outcome> {
        None
    }

    #[cfg(unix)]
    pub use crate::os_clip::{
        clear as clear_clipboard, files as clipboard_files, paste_pressed, set as set_clipboard,
    };

    #[cfg(not(unix))]
    pub fn set_clipboard(_paths: &[String], _cut: bool) -> bool {
        false
    }

    #[cfg(not(unix))]
    pub fn clipboard_files() -> Option<(Vec<String>, bool)> {
        None
    }

    #[cfg(not(unix))]
    pub fn clear_clipboard() {}

    #[cfg(not(unix))]
    pub fn paste_pressed() -> bool {
        false
    }
}
