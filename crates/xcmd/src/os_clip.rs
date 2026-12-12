//! Files on the clipboard on macOS and Linux (Windows: `os_drag.rs`).
//!
//! * **macOS**: through `arboard` (already in the build through eframe),
//!   which writes and reads file URLs on the general pasteboard, as Finder
//!   does. Finder has no cut for files: a cut is remembered here, and a
//!   paste of those same files (in xcmd) moves them. `Cmd+Option+V` moves,
//!   as in Finder.
//! * **Linux and the BSDs**: the formats file managers use, so files go
//!   both ways with GNOME Files, Dolphin, Thunar, Nemo, Caja and PCManFM:
//!   `x-special/gnome-copied-files` (`copy` or `cut`, then the URIs),
//!   `text/uri-list`, KDE's `application/x-kde-cutselection` for a cut, and
//!   the paths as text (for terminals and editors). On Wayland they go
//!   through the data-control protocol where the compositor has it (KDE,
//!   wlroots); elsewhere (GNOME, X11) through the X11 CLIPBOARD selection,
//!   which XWayland shares with Wayland programs. Both crates are already
//!   in the build through arboard.

/// Puts `paths` on the clipboard as files; `cut`: to be moved when pasted.
pub fn set(paths: &[String], cut: bool) -> bool {
    imp::set(paths, cut)
}

/// The files on the clipboard, and whether they were cut.
pub fn files() -> Option<(Vec<String>, bool)> {
    imp::files()
}

/// Empties the clipboard.
pub fn clear() {
    imp::clear()
}

/// The paste keys went down since the last frame, where they can be read
/// directly (macOS); false elsewhere, where the paste is seen as egui's
/// Paste event (with the text that comes with the files).
pub fn paste_pressed() -> bool {
    imp::paste_pressed()
}

/// `file://` URIs of `paths`, with everything but unreserved characters
/// and `/` percent-encoded.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn uri(path: &str) -> String {
    let mut out = String::from("file://");
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The local path of a `file://` URI (`file:///p`, `file://localhost/p`);
/// None for other URIs and other hosts.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn path_of(uri: &str) -> Option<String> {
    let rest = uri.trim().strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    // Paths that aren't UTF-8 can't be given to the rest of xcmd.
    String::from_utf8(out).ok()
}

/// The paths of a `text/uri-list` (comments and other URIs skipped).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_uri_list(text: &str) -> Vec<String> {
    text.lines().filter(|l| !l.starts_with('#')).filter_map(path_of).collect()
}

/// `x-special/gnome-copied-files`: `copy` or `cut`, then a URI per line.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_gnome(text: &str) -> Option<(Vec<String>, bool)> {
    let mut lines = text.lines();
    let cut = match lines.next()?.trim() {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    let paths: Vec<String> = lines.filter_map(path_of).collect();
    (!paths.is_empty()).then_some((paths, cut))
}

/// What goes on the clipboard, by format: (MIME type, bytes).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn formats(paths: &[String], cut: bool) -> Vec<(&'static str, Vec<u8>)> {
    let uris: Vec<String> = paths.iter().map(|p| uri(p)).collect();
    let text = paths.join("\n");
    let mut out = vec![
        ("x-special/gnome-copied-files", format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n")).into_bytes()),
        ("text/uri-list", (uris.join("\r\n") + "\r\n").into_bytes()),
        ("text/plain;charset=utf-8", text.clone().into_bytes()),
        ("UTF8_STRING", text.into_bytes()),
    ];
    if cut {
        out.push(("application/x-kde-cutselection", b"1".to_vec()));
    }
    out
}

/// Files from what the clipboard offers: `read(type)` reads one format.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn files_from(offered: &[String], mut read: impl FnMut(&str) -> Option<Vec<u8>>) -> Option<(Vec<String>, bool)> {
    let has = |t: &str| offered.iter().any(|o| o == t);
    if has("x-special/gnome-copied-files") {
        if let Some(found) = read("x-special/gnome-copied-files").and_then(|b| parse_gnome(&String::from_utf8_lossy(&b))) {
            return Some(found);
        }
    }
    if !has("text/uri-list") {
        return None;
    }
    let paths = parse_uri_list(&String::from_utf8_lossy(&read("text/uri-list")?));
    if paths.is_empty() {
        return None;
    }
    let cut = has("application/x-kde-cutselection")
        && read("application/x-kde-cutselection").is_some_and(|b| b.first() == Some(&b'1'));
    Some((paths, cut))
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// The files last cut in xcmd, as the file system names them.
    static CUT: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);

    fn canonical(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
        paths.into_iter().map(|p| std::fs::canonicalize(&p).unwrap_or(p)).collect()
    }

    pub fn set(paths: &[String], cut: bool) -> bool {
        let Ok(mut clipboard) = arboard::Clipboard::new() else { return false };
        if clipboard.set().file_list(paths).is_err() {
            return false;
        }
        *CUT.lock().unwrap_or_else(|e| e.into_inner()) = cut.then(|| canonical(paths.iter().map(PathBuf::from)));
        true
    }

    pub fn files() -> Option<(Vec<String>, bool)> {
        let mut clipboard = arboard::Clipboard::new().ok()?;
        let files = clipboard.get().file_list().ok().filter(|f| !f.is_empty())?;
        let cut = CUT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|c| *c == canonical(files.clone()));
        Some((files.into_iter().map(|p| p.to_string_lossy().into_owned()).collect(), cut))
    }

    pub fn clear() {
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            let _ = clipboard.clear();
        }
        *CUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
        fn CGEventSourceFlagsState(state: i32) -> u64;
    }

    /// `kCGEventSourceStateCombinedSessionState`.
    const COMBINED: i32 = 0;
    /// `kVK_ANSI_V`.
    const KEY_V: u16 = 0x09;
    const SHIFT: u64 = 1 << 17;
    const CONTROL: u64 = 1 << 18;
    const COMMAND: u64 = 1 << 20;

    /// Cmd+V, and Cmd+Option+V (which moves). egui reports a paste only
    /// when the pasteboard holds text, and never Cmd+Option+V.
    pub fn paste_pressed() -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};
        static WAS: AtomicBool = AtomicBool::new(false);
        // SAFETY: plain calls.
        let (v, flags) = unsafe { (CGEventSourceKeyState(COMBINED, KEY_V), CGEventSourceFlagsState(COMBINED)) };
        let now = v && flags & COMMAND != 0 && flags & (CONTROL | SHIFT) == 0;
        // Always remembered, so the next press is seen as a new one.
        let was = WAS.swap(now, Ordering::Relaxed);
        now && !was
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, Property, SelectionNotifyEvent,
        SelectionRequestEvent, Window, WindowClass, SELECTION_NOTIFY_EVENT,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;
    use x11rb::{CURRENT_TIME, NONE};

    /// How long a paste waits for the program that owns the clipboard.
    const TIMEOUT: Duration = Duration::from_millis(800);

    pub fn set(paths: &[String], cut: bool) -> bool {
        let formats = super::formats(paths, cut);
        if wayland::usable() {
            if wayland::set(&formats) {
                return true;
            }
        }
        x11::set(formats)
    }

    pub fn files() -> Option<(Vec<String>, bool)> {
        if wayland::usable() {
            if let Some(offered) = wayland::offered() {
                return super::files_from(&offered, wayland::read);
            }
        }
        x11::files()
    }

    pub fn clear() {
        if wayland::usable() && wayland::clear() {
            return;
        }
        x11::clear();
    }

    pub fn paste_pressed() -> bool {
        false
    }

    /// The data-control protocol, where the compositor has it.
    mod wayland {
        use std::io::Read;
        use std::sync::atomic::{AtomicBool, Ordering};

        use wl_clipboard_rs::{copy, paste};

        /// Cleared once the compositor turned out not to have it.
        static USABLE: AtomicBool = AtomicBool::new(true);

        pub fn usable() -> bool {
            std::env::var_os("WAYLAND_DISPLAY").is_some() && USABLE.load(Ordering::Relaxed)
        }

        fn missing(e: &paste::Error) -> bool {
            matches!(e, paste::Error::MissingProtocol { .. } | paste::Error::WaylandConnection(_))
        }

        /// The MIME types on the clipboard (empty if it is empty); None
        /// if data-control can't be used here.
        pub fn offered() -> Option<Vec<String>> {
            match paste::get_mime_types(paste::ClipboardType::Regular, paste::Seat::Unspecified) {
                Ok(types) => Some(types.into_iter().collect()),
                Err(paste::Error::ClipboardEmpty | paste::Error::NoSeats) => Some(Vec::new()),
                Err(e) => {
                    if missing(&e) {
                        USABLE.store(false, Ordering::Relaxed);
                    }
                    None
                }
            }
        }

        pub fn read(mime: &str) -> Option<Vec<u8>> {
            let (mut pipe, _) =
                paste::get_contents(paste::ClipboardType::Regular, paste::Seat::Unspecified, paste::MimeType::Specific(mime))
                    .ok()?;
            let mut out = Vec::new();
            pipe.read_to_end(&mut out).ok()?;
            Some(out)
        }

        pub fn set(formats: &[(&str, Vec<u8>)]) -> bool {
            let sources = formats
                .iter()
                .map(|(mime, bytes)| copy::MimeSource {
                    source: copy::Source::Bytes(bytes.clone().into_boxed_slice()),
                    mime_type: copy::MimeType::Specific((*mime).to_owned()),
                })
                .collect();
            // Served from a process of its own, so it outlives xcmd, as
            // wl-copy does.
            match copy::Options::new().copy_multi(sources) {
                Ok(()) => true,
                Err(copy::Error::MissingProtocol { .. } | copy::Error::WaylandConnection(_)) => {
                    USABLE.store(false, Ordering::Relaxed);
                    false
                }
                Err(_) => false,
            }
        }

        pub fn clear() -> bool {
            copy::clear(copy::ClipboardType::Regular, copy::Seat::All).is_ok()
        }
    }

    /// The X11 CLIPBOARD selection.
    mod x11 {
        use super::*;

        struct Atoms {
            clipboard: Atom,
            targets: Atom,
            incr: Atom,
            property: Atom,
        }

        fn atom(conn: &RustConnection, name: &str) -> Option<Atom> {
            Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
        }

        fn atom_name(conn: &RustConnection, atom: Atom) -> Option<String> {
            Some(String::from_utf8_lossy(&conn.get_atom_name(atom).ok()?.reply().ok()?.name).into_owned())
        }

        fn atoms(conn: &RustConnection) -> Option<Atoms> {
            Some(Atoms {
                clipboard: atom(conn, "CLIPBOARD")?,
                targets: atom(conn, "TARGETS")?,
                incr: atom(conn, "INCR")?,
                property: atom(conn, "XCMD_CLIPBOARD")?,
            })
        }

        /// A connection with a window of its own (never mapped).
        fn connect(events: EventMask) -> Option<(RustConnection, Window)> {
            let (conn, screen) = x11rb::connect(None).ok()?;
            let root = conn.setup().roots.get(screen)?.root;
            let window = conn.generate_id().ok()?;
            let aux = CreateWindowAux::new().event_mask(events);
            conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux).ok()?.check().ok()?;
            Some((conn, window))
        }

        /// What xcmd offers while it owns the clipboard: (atom, bytes).
        struct Owner {
            conn: Arc<RustConnection>,
            window: Window,
            clipboard: Atom,
            targets: Atom,
            data: Arc<Mutex<Vec<(Atom, Vec<u8>)>>>,
        }

        static OWNER: OnceLock<Option<Owner>> = OnceLock::new();

        /// The owner's connection, started the first time with a thread
        /// that answers other programs' requests for the clipboard.
        fn owner() -> Option<&'static Owner> {
            OWNER
                .get_or_init(|| {
                    let (conn, window) = connect(EventMask::NO_EVENT)?;
                    let a = atoms(&conn)?;
                    let owner = Owner {
                        conn: Arc::new(conn),
                        window,
                        clipboard: a.clipboard,
                        targets: a.targets,
                        data: Arc::new(Mutex::new(Vec::new())),
                    };
                    let (conn, data, targets) = (owner.conn.clone(), owner.data.clone(), owner.targets);
                    std::thread::Builder::new().name("clipboard".into()).spawn(move || serve(&conn, &data, targets)).ok()?;
                    Some(owner)
                })
                .as_ref()
        }

        fn serve(conn: &RustConnection, data: &Mutex<Vec<(Atom, Vec<u8>)>>, targets: Atom) {
            while let Ok(event) = conn.wait_for_event() {
                match event {
                    Event::SelectionRequest(req) => {
                        let data = data.lock().unwrap_or_else(|e| e.into_inner());
                        answer(conn, &req, &data, targets);
                    }
                    // Another program took the clipboard.
                    Event::SelectionClear(_) => data.lock().unwrap_or_else(|e| e.into_inner()).clear(),
                    _ => {}
                }
            }
        }

        fn answer(conn: &RustConnection, req: &SelectionRequestEvent, data: &[(Atom, Vec<u8>)], targets: Atom) {
            // Old programs ask with no property: the target is used.
            let property = if req.property == NONE { req.target } else { req.property };
            let done = if data.is_empty() {
                false
            } else if req.target == targets {
                let mut list: Vec<Atom> = vec![targets];
                list.extend(data.iter().map(|(a, _)| *a));
                conn.change_property32(PropMode::REPLACE, req.requestor, property, AtomEnum::ATOM, &list).is_ok()
            } else if let Some((target, bytes)) = data.iter().find(|(a, _)| *a == req.target) {
                conn.change_property8(PropMode::REPLACE, req.requestor, property, *target, bytes).is_ok()
            } else {
                false
            };
            let notify = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property: if done { property } else { NONE },
            };
            let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
            let _ = conn.flush();
        }

        pub fn set(formats: Vec<(&str, Vec<u8>)>) -> bool {
            let Some(owner) = owner() else { return false };
            let conn = &*owner.conn;
            let mut list = Vec::new();
            for (mime, bytes) in formats {
                let Some(a) = atom(conn, mime) else { return false };
                list.push((a, bytes));
            }
            *owner.data.lock().unwrap_or_else(|e| e.into_inner()) = list;
            if conn.set_selection_owner(owner.window, owner.clipboard, CURRENT_TIME).is_err() {
                return false;
            }
            conn.get_selection_owner(owner.clipboard).ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.owner == owner.window)
        }

        pub fn clear() {
            if let Some(owner) = owner() {
                owner.data.lock().unwrap_or_else(|e| e.into_inner()).clear();
                let _ = owner.conn.set_selection_owner(NONE, owner.clipboard, CURRENT_TIME);
                let _ = owner.conn.flush();
            }
        }

        /// A paste: a connection of its own, which asks the owner for one
        /// format at a time.
        struct Reader {
            conn: RustConnection,
            window: Window,
            atoms: Atoms,
        }

        impl Reader {
            fn new() -> Option<Reader> {
                let (conn, window) = connect(EventMask::PROPERTY_CHANGE)?;
                let atoms = atoms(&conn)?;
                Some(Reader { conn, window, atoms })
            }

            fn next_event(&self, deadline: Instant) -> Option<Event> {
                loop {
                    if let Some(event) = self.conn.poll_for_event().ok()? {
                        return Some(event);
                    }
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }

            /// The clipboard in format `target`: (type, bytes).
            fn read(&self, target: Atom) -> Option<(Atom, Vec<u8>)> {
                let a = &self.atoms;
                self.conn.convert_selection(self.window, a.clipboard, target, a.property, CURRENT_TIME).ok()?;
                self.conn.flush().ok()?;
                let deadline = Instant::now() + super::TIMEOUT;
                loop {
                    match self.next_event(deadline)? {
                        Event::SelectionNotify(e) if e.requestor == self.window => {
                            if e.property == NONE {
                                return None;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                let reply = self.take()?;
                if reply.0 != a.incr {
                    return Some(reply);
                }
                // Large data comes in pieces, each in a new value of the
                // property, until an empty one.
                let mut bytes = Vec::new();
                let mut kind = NONE;
                loop {
                    match self.next_event(Instant::now() + super::TIMEOUT)? {
                        Event::PropertyNotify(e) if e.atom == a.property && e.state == Property::NEW_VALUE => {
                            let (k, piece) = self.take()?;
                            if piece.is_empty() {
                                return Some((kind, bytes));
                            }
                            kind = k;
                            bytes.extend(piece);
                        }
                        _ => {}
                    }
                }
            }

            /// Reads and deletes the property.
            fn take(&self) -> Option<(Atom, Vec<u8>)> {
                let reply = self
                    .conn
                    .get_property(true, self.window, self.atoms.property, AtomEnum::ANY, 0, u32::MAX / 4)
                    .ok()?
                    .reply()
                    .ok()?;
                Some((reply.type_, reply.value))
            }

            fn offered(&self) -> Option<Vec<String>> {
                let (_, bytes) = self.read(self.atoms.targets)?;
                let atoms = bytes.chunks_exact(4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]));
                Some(atoms.filter_map(|a| atom_name(&self.conn, a)).collect())
            }
        }

        pub fn files() -> Option<(Vec<String>, bool)> {
            let reader = Reader::new()?;
            let offered = reader.offered()?;
            super::super::files_from(&offered, |mime| reader.read(atom(&reader.conn, mime)?).map(|(_, b)| b))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_round_trip() {
        for p in ["/home/me/a b.txt", "/tmp/50%/#1?", "/žltý kôň/ü", "/x/[y]{z}"] {
            assert_eq!(path_of(&uri(p)).as_deref(), Some(p), "{p}");
        }
        assert_eq!(uri("/a b"), "file:///a%20b");
        assert_eq!(path_of("file://localhost/etc/hosts").as_deref(), Some("/etc/hosts"));
        assert_eq!(path_of("file://server/share/x"), None, "other hosts");
        assert_eq!(path_of("https://example.com/"), None);
        assert_eq!(path_of("file:///a%2"), Some("/a%2".into()), "a broken escape stays as is");
    }

    #[test]
    fn reads_what_file_managers_put() {
        assert_eq!(parse_uri_list("# comment\r\nfile:///a\r\nfile:///b%20c\r\n"), ["/a", "/b c"]);
        assert_eq!(parse_gnome("cut\nfile:///a\nfile:///b"), Some((vec!["/a".into(), "/b".into()], true)));
        assert_eq!(parse_gnome("copy\nfile:///a"), Some((vec!["/a".into()], false)));
        assert_eq!(parse_gnome("move\nfile:///a"), None);
        let offered = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // KDE: a URI list, and a mark when cut.
        let kde = offered(&["text/uri-list", "application/x-kde-cutselection"]);
        let read = |t: &str| match t {
            "text/uri-list" => Some(b"file:///k\r\n".to_vec()),
            "application/x-kde-cutselection" => Some(b"1".to_vec()),
            _ => None,
        };
        assert_eq!(files_from(&kde, read), Some((vec!["/k".into()], true)));
        assert_eq!(files_from(&offered(&["UTF8_STRING"]), read), None, "text alone isn't files");
    }

    #[test]
    fn writes_every_format() {
        let paths = ["/a b".to_owned(), "/c".to_owned()];
        let f = formats(&paths, true);
        let get = |t: &str| String::from_utf8(f.iter().find(|(m, _)| *m == t).unwrap().1.clone()).unwrap();
        assert_eq!(get("x-special/gnome-copied-files"), "cut\nfile:///a%20b\nfile:///c");
        assert_eq!(get("text/uri-list"), "file:///a%20b\r\nfile:///c\r\n");
        assert_eq!(get("UTF8_STRING"), "/a b\n/c");
        assert_eq!(get("application/x-kde-cutselection"), "1");
        assert!(!formats(&paths, false).iter().any(|(m, _)| m.contains("kde")), "only a cut is marked");
        let offered: Vec<String> = f.iter().map(|(m, _)| m.to_string()).collect();
        let read = |t: &str| f.iter().find(|(m, _)| *m == t).map(|(_, b)| b.clone());
        assert_eq!(files_from(&offered, read), Some((paths.to_vec(), true)));
    }

    /// Against a real X server (Xvfb), when one is there: what xcmd puts on
    /// the clipboard reads back, cut stays cut, and clearing empties it.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn x11_round_trip() {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() || x11rb::connect(None).is_err() {
            return;
        }
        let paths = vec!["/tmp/a b.txt".to_owned(), "/tmp/ž".to_owned()];
        assert!(set(&paths, true));
        assert_eq!(files(), Some((paths.clone(), true)));
        assert!(set(&paths[..1], false));
        assert_eq!(files(), Some((paths[..1].to_vec(), false)));
        clear();
        assert_eq!(files(), None);
    }
}
