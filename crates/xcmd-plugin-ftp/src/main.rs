//! The FTP plugin: files on FTP servers, encrypted with TLS (FTPS) where
//! the server can, in saved connections.

mod backend;
mod client;
mod listing;
mod session;

#[cfg(test)]
mod tests;

fn main() -> std::io::Result<()> {
    xcmd_plugin_kit::run(xcmd_plugin_kit::server::Remote::new(backend::Backend_))
}
