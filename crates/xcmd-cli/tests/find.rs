//! Find files with the real local plugin: a search through a folder tree.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xcmd_core::find::{Criteria, Finder, Found};
use xcmd_core::search::Query;
use xcmd_core::host::PluginHost;

fn search(root: &std::path::Path, criteria: Criteria) -> Vec<Found> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let host = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
    let finder = Finder::start(host, vec![root.to_str().unwrap().to_owned()], None, criteria, Arc::new(|| {}));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut found = Vec::new();
    while finder.is_running() {
        assert!(Instant::now() < deadline, "the search did not finish");
        found.extend(finder.take_found());
        std::thread::sleep(Duration::from_millis(5));
    }
    found.extend(finder.take_found());
    let stats = finder.stats();
    assert!(!stats.stopped && stats.unreadable == 0, "{stats:?}");
    found.sort_by(|a, b| (&a.rel, &a.entry.name).cmp(&(&b.rel, &b.entry.name)));
    found
}

fn rel(found: &[Found], sep: &str) -> Vec<String> {
    found.iter().map(|f| xcmd_core::path::join(&f.rel, &f.entry.name, sep)).collect()
}

#[test]
fn finds_names_below_a_folder_and_leaves_out_excluded_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src").join("deep")).unwrap();
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(root.join("Report Q3.pdf"), "x").unwrap();
    std::fs::write(root.join("Q3 report.pdf"), "x").unwrap();
    std::fs::write(root.join("src").join("report.rs"), "fn main() {}").unwrap();
    std::fs::write(root.join("src").join("deep").join("reports-old.txt"), "").unwrap();
    std::fs::write(root.join("target").join("report.o"), "").unwrap();
    std::fs::write(root.join("notes.txt"), "").unwrap();
    let sep = std::path::MAIN_SEPARATOR_STR;

    // From the start of the name, as quick search reads it.
    let names = Query::parse("rep | target/").unwrap();
    let found = search(root, Criteria { names, ..Criteria::default() });
    let deep = format!("src{sep}deep{sep}reports-old.txt");
    let src = format!("src{sep}report.rs");
    assert_eq!(rel(&found, sep), ["Report Q3.pdf", src.as_str(), deep.as_str()]);
    assert!(found.iter().all(|f| f.path(sep).starts_with(root.to_str().unwrap()) || cfg!(windows)));

    // Sizes come from the plugin's Size column.
    let names = Query::parse("*.rs").unwrap();
    let found = search(root, Criteria { names, min_size: Some(5), ..Criteria::default() });
    assert_eq!(rel(&found, sep), [src.as_str()]);

    // Only the folder itself.
    let found = search(root, Criteria { names: Query::parse("*.txt").unwrap(), depth: Some(0), ..Criteria::default() });
    assert_eq!(rel(&found, sep), ["notes.txt"]);
}
