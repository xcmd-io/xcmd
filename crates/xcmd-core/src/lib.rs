//! GUI-independent core of Cross Commander.
//!
//! * [`host`] — starts plugin processes and talks the protocol with them on a
//!   background thread.
//! * [`listing`] — the model behind one panel: merges cached rows with rows
//!   streaming in from the plugin, sorts and filters them.
//! * [`columns`] — the user's column settings (shown, order, widths), applied
//!   on top of the columns a plugin declares.
//! * [`cache`] — an LRU cache of directory listings, so revisiting a folder
//!   shows its contents instantly while it is being re-read.
//! * [`size_cache`] — folder sizes calculated before, kept so folders show
//!   them on entering (dimmed, until calculated again).
//! * [`path`] — separator-aware path helpers (plugins decide their separator).
//! * [`select`] — selecting items by wildcard pattern.
//! * [`compare`] — compare mode: the items of two folders paired up as a diff.
//! * [`search`] — quick search and the panel filter: matching names as typed.
//! * [`edit`] — the one-line text of the search box, with a caret and a selection.
//! * [`find`] — Find files (Alt+F7): what to look for, and the search below folders.
//! * [`rename`] — Multi-rename (Ctrl+M): new names from a pattern, checked,
//!   in an order that works, and a log to undo them.
//! * [`props`] — Properties (Alt+Enter): the selection's values merged,
//!   the user's edits as relative changes, a summary, and their undo.
//! * [`view`] — the file viewer's model: reading parts of files, the line map.

pub mod cache;
pub mod clash;
pub mod columns;
pub mod compare;
pub mod compare_content;
pub mod config;
pub mod copy_differences;
pub mod csv_export;
pub mod cross_transfer;
pub mod fmt;
pub mod shell;
pub mod size_cache;
pub mod edit;
pub mod find;
pub mod folder_watch;
pub mod host;
pub mod listing;
pub mod local_move;
pub mod mount;
mod range;
pub mod path;
pub mod props;
pub mod registry;
pub mod rename;
pub mod search;
pub mod secrets;
pub mod select;
pub mod transfer;
pub mod view;

pub use xcmd_protocol as protocol;

/// Bytes as lower-case hex (a checksum).
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
