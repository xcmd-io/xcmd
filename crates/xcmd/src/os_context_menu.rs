//! The system's context menu for a local file or folder.

#[cfg(windows)]
pub fn show(window: Option<isize>, path: &str) -> Result<bool, String> {
    imp::show(window, path)
}

#[cfg(not(windows))]
pub fn show(_window: Option<isize>, _path: &str) -> Result<bool, String> {
    Err("the system context menu is unavailable on this platform".into())
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    use windows::core::{Interface, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, SHBindToParent, SHParseDisplayName,
        CMINVOKECOMMANDINFO, CMF_EXTENDEDVERBS, CMIC_MASK_SHIFT_DOWN, IContextMenu, IContextMenu2,
        IContextMenu3, IShellFolder,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, DestroyMenu, GetCursorPos, TrackPopupMenu, HMENU, SW_SHOWNORMAL, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    };

    #[cfg(test)]
    mod tests {
        #[test]
        fn missing_item_reports_a_shell_error() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("missing-item");
            let error = super::show(Some(1), path.to_str().unwrap()).unwrap_err();
            assert!(error.contains("can't resolve the item"), "{error}");
        }
    }

    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // Balances the successful initialization on this thread.
            unsafe { CoUninitialize() };
        }
    }

    struct Pidl(*mut ITEMIDLIST);
    impl Drop for Pidl {
        fn drop(&mut self) {
            // SHParseDisplayName allocated this ID list.
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }

    struct Menu(HMENU);
    impl Drop for Menu {
        fn drop(&mut self) {
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }

    struct MenuHandlers {
        third: Option<IContextMenu3>,
        second: Option<IContextMenu2>,
    }

    unsafe extern "system" fn menu_proc(
        hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, data: usize,
    ) -> LRESULT {
        if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
            // The subclass owns this allocation until it is removed.
            let handlers = unsafe { &*(data as *const MenuHandlers) };
            if let Some(menu) = &handlers.third {
                let mut result = LRESULT(0);
                if unsafe { menu.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result)) }.is_ok() {
                    return result;
                }
            } else if msg != WM_MENUCHAR {
                if let Some(menu) = &handlers.second {
                    if unsafe { menu.HandleMenuMsg(msg, wparam, lparam) }.is_ok() {
                        return LRESULT(if matches!(msg, WM_DRAWITEM | WM_MEASUREITEM) { 1 } else { 0 });
                    }
                }
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    pub fn show(window: Option<isize>, path: &str) -> Result<bool, String> {
        let hwnd = HWND(window.filter(|&handle| handle != 0).ok_or("the main window is unavailable")? as *mut c_void);
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        hr.ok().map_err(|e| format!("COM initialization failed: {e}"))?;
        let _com = Com;

        if path.contains('\0') {
            return Err("the path contains a null character".into());
        }
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut raw = null_mut();
        unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut raw, 0, None) }
            .map_err(|e| format!("can't resolve the item: {e}"))?;
        if raw.is_null() {
            return Err("the shell returned an empty item ID".into());
        }
        let pidl = Pidl(raw);
        let mut child = null_mut();
        let folder: IShellFolder = unsafe { SHBindToParent(pidl.0, Some(&mut child)) }
            .map_err(|e| format!("can't open the item's folder: {e}"))?;
        if child.is_null() {
            return Err("the shell returned an empty child ID".into());
        }
        let menu: IContextMenu = unsafe { folder.GetUIObjectOf(hwnd, &[child], None) }
            .map_err(|e| format!("can't get the item's menu: {e}"))?;
        let popup = Menu(unsafe { CreatePopupMenu() }.map_err(|e| format!("can't create the menu: {e}"))?);
        unsafe { menu.QueryContextMenu(popup.0, 0, 1, 0x7fff, CMF_EXTENDEDVERBS) }
            .ok().map_err(|e| format!("can't populate the menu: {e}"))?;

        let handlers = Box::new(MenuHandlers { third: menu.cast().ok(), second: menu.cast().ok() });
        let id = Box::into_raw(handlers) as usize;
        if !unsafe { SetWindowSubclass(hwnd, Some(menu_proc), id, id) }.as_bool() {
            unsafe { drop(Box::from_raw(id as *mut MenuHandlers)) };
            return Err(format!("can't attach the menu to the window: {}", std::io::Error::last_os_error()));
        }
        let mut point = POINT::default();
        let point_result = unsafe { GetCursorPos(&mut point) };
        let selected = if point_result.is_ok() {
            unsafe { TrackPopupMenu(popup.0, TPM_RETURNCMD | TPM_RIGHTBUTTON, point.x, point.y, None, hwnd, None) }.0 as u32
        } else {
            0
        };
        let removed = unsafe { RemoveWindowSubclass(hwnd, Some(menu_proc), id) }.as_bool();
        if !removed {
            // Keep the callback data alive if the subclass is still installed.
            return Err(format!("can't detach the menu from the window: {}", std::io::Error::last_os_error()));
        }
        unsafe { drop(Box::from_raw(id as *mut MenuHandlers)) };
        point_result.map_err(|e| format!("can't locate the pointer: {e}"))?;
        if selected == 0 {
            return Ok(false);
        }
        let info = CMINVOKECOMMANDINFO {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
            fMask: CMIC_MASK_SHIFT_DOWN,
            hwnd,
            // Shell command IDs are offsets encoded as MAKEINTRESOURCE.
            lpVerb: PCSTR((selected - 1) as usize as *const u8),
            lpParameters: PCSTR(null()),
            lpDirectory: PCSTR(null()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { menu.InvokeCommand(&info) }.map_err(|e| format!("can't run the selected command: {e}"))?;
        Ok(true)
    }
}
