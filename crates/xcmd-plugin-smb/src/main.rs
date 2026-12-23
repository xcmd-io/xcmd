//! The SMB plugin: Windows file sharing (SMB 2 and 3, as Windows, macOS,
//! Samba and NAS boxes serve it), in saved connections. A connection is a
//! server; its folders are the server's shares.

mod backend;
mod session;

fn main() -> std::io::Result<()> {
    xcmd_plugin_kit::run(xcmd_plugin_kit::server::Remote::new(backend::Backend_))
}
