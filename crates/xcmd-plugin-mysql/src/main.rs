//! MariaDB and MySQL for Cross Commander: saved connections, then each
//! server's databases and their objects as folders, `.sql` scripts of them
//! to view, tables' rows in a grid, and a SQL console. See `paths` for
//! where things are.

mod catalog;
mod connection;
mod console;
mod paths;
mod plugin;
mod rows;
mod server;

#[cfg(test)]
mod tests;

fn main() -> std::io::Result<()> {
    xcmd_plugin_kit::run(plugin::MySqlPlugin { server: server::MySql::new() })
}
