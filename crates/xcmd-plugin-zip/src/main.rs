use std::io;
use std::path::PathBuf;

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let Some(snapshot) = args.next().map(PathBuf::from) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an archive snapshot path",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one archive snapshot path",
        ));
    }
    if snapshot == std::path::Path::new("--describe-container") {
        xcmd_plugin_zip::describe()
    } else if snapshot == std::path::Path::new("--range") {
        xcmd_plugin_zip::run_ranges()
    } else {
        xcmd_plugin_zip::run(&snapshot)
    }
}
