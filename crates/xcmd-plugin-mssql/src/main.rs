//! Microsoft SQL Server for Cross Commander: saved connections, then each
//! server's databases and their objects as folders, and `.sql` scripts of
//! them to view. See `paths` for where things are.

mod catalog;
mod connection;
mod console;
mod link;
mod paths;
mod plugin;
mod rows;
mod script;
mod server;

#[cfg(test)]
mod tests;

fn main() -> std::io::Result<()> {
    xcmd_plugin_kit::run(plugin::Mssql { server: server::SqlServer::new() })
}
