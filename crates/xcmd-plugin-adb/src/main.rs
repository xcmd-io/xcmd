//! The Android plugin: the files of phones and tablets connected over USB
//! or Wi-Fi debugging, through the adb server.

mod adb;
mod backend;
mod session;
mod terminal;

#[cfg(test)]
mod tests;

fn main() -> std::io::Result<()> {
    xcmd_plugin_kit::run(xcmd_plugin_kit::server::Remote::new(backend::Backend_))
}
