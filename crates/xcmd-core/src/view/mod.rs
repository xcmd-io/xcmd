//! The file viewer's model, independent of the GUI.
//!
//! A viewed file is never read as a whole. It is read in [`doc::BLOCK`]-sized
//! blocks, on demand, by a background thread ([`source`] does the reading);
//! the [`doc::Doc`] keeps the blocks read recently and, for every block ever
//! read, how many lines start in it. From those counts it estimates where any
//! byte offset is (in lines) and which offset a position is at, so the
//! scrollbar can be drawn for a file of any size and gets more precise the
//! more of the file has been seen.
//!
//! * [`source`] — reading bytes at an offset (local files).
//! * [`detect`] — text or binary, and which text encoding.
//! * [`encoding`] — newlines and decoding for each encoding.
//! * [`doc`] — the block cache and the sparse line map.
//! * [`fenwick`] — prefix sums for the line map.
//! * [`loader`] — the background thread that opens and reads files.
//! * [`text`] — scrolling through text, wrapped or not.
//! * [`search`] — finding text or bytes, on a thread of its own.
//! * [`goto`] — reading where "Go to" should go.

pub mod detect;
pub mod csv;
pub mod diff;
pub mod doc;
pub mod encoding;
pub mod fenwick;
pub mod format;
pub mod goto;
pub mod loader;
pub mod search;
pub mod source;
pub mod text;
