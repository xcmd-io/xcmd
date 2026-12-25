//! The WebDAV plugin: files on WebDAV servers (Nextcloud, ownCloud,
//! SharePoint's and NAS boxes' WebDAV, Apache mod_dav…) in saved
//! connections.

mod backend;
mod dav;
mod http;
mod xml;

#[cfg(test)]
mod tests;

fn main() -> std::io::Result<()> {
    xcmd_plugin_kit::run(xcmd_plugin_kit::server::Remote::new(backend::Backend_))
}
