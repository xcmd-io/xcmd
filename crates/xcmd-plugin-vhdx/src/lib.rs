//! Read-only VHDX virtual disk images.

mod disk;
mod filesystem;
mod live;
mod provider;

pub use provider::{info as plugin_info, run};
