//! Dragging items out of xcmd into other programs (Explorer, the desktop,
//! an e-mail…). Windows only for now.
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
}

/// Hands a drag of `paths` (full paths of local items, all in one folder)
/// to the system and waits for it to end. `window`: the main window's
/// handle. None where this is not supported (other systems, or the items
/// couldn't be described to the shell).
pub fn drag_out(window: Option<isize>, paths: &[String]) -> Option<Outcome> {
    imp::drag_out(window?, paths)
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
        get_data: usize,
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
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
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

    pub fn drag_out(window: isize, paths: &[String]) -> Option<Outcome> {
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
        // SAFETY: the ID lists are valid for the call; `data` receives an
        // IDataObject that we release below.
        let hr = unsafe {
            SHCreateDataObject(folder_pidl, children.len() as u32, children.as_ptr(), null_mut(), &IID_IDATAOBJECT, &mut data)
        };
        if hr < 0 || data.is_null() {
            return None;
        }
        // SAFETY: `data` is a live COM object; its first field is the vtable.
        let vtbl = unsafe { &**(data as *mut *const DataObjectVtbl) };
        prefer_copy(data, vtbl);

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

    /// Sets "Preferred DropEffect" to copy: targets then copy unless the
    /// user holds Shift, whatever drives the items are on.
    fn prefer_copy(data: *mut c_void, vtbl: &DataObjectVtbl) {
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
            *p = DROPEFFECT_COPY;
            GlobalUnlock(h);
            let format = FormatEtc { cf_format: cf as u16, ptd: null_mut(), aspect: DVASPECT_CONTENT, lindex: -1, tymed: TYMED_HGLOBAL };
            let medium = StgMedium { tymed: TYMED_HGLOBAL, hglobal: h, unk_for_release: null_mut() };
            if (vtbl.set_data)(data, &format, &medium, 1) < 0 {
                GlobalFree(h);
            }
        }
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
mod imp {
    use super::Outcome;

    pub fn drag_out(_window: isize, _paths: &[String]) -> Option<Outcome> {
        None
    }
}
