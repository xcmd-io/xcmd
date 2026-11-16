//! GUI-independent core of Cross Commander.
//!
//! * [`host`] — starts plugin processes and talks the protocol with them on a
//!   background thread.
//! * [`listing`] — the model behind one panel: merges cached rows with rows
//!   streaming in from the plugin, sorts and filters them.
//! * [`cache`] — an LRU cache of directory listings, so revisiting a folder
//!   shows its contents instantly while it is being re-read.
//! * [`path`] — separator-aware path helpers (plugins decide their separator).
//! * [`select`] — selecting items by wildcard pattern.

pub mod cache;
pub mod host;
pub mod listing;
pub mod path;
pub mod select;

pub use xcmd_protocol as protocol;
