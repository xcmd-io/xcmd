//! The user's own commands: command lines with a name, kept in the settings
//! file (`[[app.commands]]`), in which placeholders stand for items and
//! folders of the panels.
//!
//! A line is split into words first and the placeholders are filled in
//! after, each value within its word. The program is started without a
//! shell. So a name with spaces or `&` stays part of one argument, and the
//! user never has to quote a placeholder.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use xcmd_core::path;

use crate::remote_edit::split_command;

/// Which items a command is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Kinds {
    #[default]
    Any,
    Files,
    Folders,
}

/// A command of the user's.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OwnCommand {
    pub name: String,
    /// The command line.
    pub run: String,
    /// Run in the panel's terminal, not in the background.
    pub terminal: bool,
    /// Run once for each selected item.
    pub each: bool,
    /// Say when the program ends with a failure.
    pub report: bool,
    pub kinds: Kinds,
    /// Lower case, without the dot. None: any file.
    pub extensions: Vec<String>,
}

impl OwnCommand {
    /// Read from a `[[app.commands]]` table: None without a name or a
    /// command line.
    fn from_table(t: &toml::Table) -> Option<OwnCommand> {
        let text = |key: &str| t.get(key).and_then(toml::Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let flag = |key: &str, default: bool| t.get(key).and_then(toml::Value::as_bool).unwrap_or(default);
        let extensions = t.get("extensions").and_then(toml::Value::as_array).into_iter().flatten()
            .filter_map(toml::Value::as_str)
            .map(|e| e.trim().trim_start_matches('.').to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        Some(OwnCommand {
            name: text("name")?.to_owned(),
            run: text("run")?.to_owned(),
            terminal: text("in") == Some("terminal"),
            each: flag("each", false),
            report: flag("report", true),
            kinds: match text("kinds") {
                Some("files") => Kinds::Files,
                Some("folders") => Kinds::Folders,
                _ => Kinds::Any,
            },
            extensions,
        })
    }

    /// The commands of a settings file, in order. Those without a name or a
    /// command line are left out.
    pub fn read_all(config: &toml::Table) -> Vec<OwnCommand> {
        let commands = config.get("app").and_then(|app| app.get("commands")).and_then(toml::Value::as_array);
        commands.into_iter().flatten().filter_map(toml::Value::as_table).filter_map(OwnCommand::from_table).collect()
    }

    /// Whether it is for the items it would be given: with `%s`, those
    /// selected, else the one under the cursor.
    pub fn fits(&self, place: &Place) -> bool {
        if self.kinds == Kinds::Any && self.extensions.is_empty() {
            return true;
        }
        let selection = parse(&self.run).is_ok_and(|words| words.iter().flatten().any(|p| *p == Part::Value(What::Selection, false)));
        let items: Vec<&PlaceItem> = if selection { place.selection.iter().collect() } else { place.cursor.iter().collect() };
        !items.is_empty() && items.iter().all(|item| self.fits_item(item))
    }

    fn fits_item(&self, item: &PlaceItem) -> bool {
        let kind = match self.kinds {
            Kinds::Any => true,
            Kinds::Files => !item.is_dir,
            Kinds::Folders => item.is_dir,
        };
        // (Extensions are those of files.)
        let extension = || Path::new(&item.name).extension().map(|e| e.to_string_lossy().to_lowercase());
        kind && (self.extensions.is_empty() || !item.is_dir && extension().is_some_and(|e| self.extensions.contains(&e)))
    }
}

/// An item of a panel.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PlaceItem {
    /// Its full path.
    pub path: String,
    pub name: String,
    pub is_dir: bool,
}

/// What a panel shows, for the placeholders.
#[derive(Clone, Default, Debug)]
pub struct Place {
    /// The folder. None where there is none (the drives, search results).
    pub folder: Option<String>,
    pub cursor: Option<PlaceItem>,
    /// The selected items, or else the one under the cursor.
    pub selection: Vec<PlaceItem>,
    /// Why nothing here can be given to a program of this computer, as the
    /// end of "… panel".
    pub unusable: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum What {
    /// `%f`: the path of the item under the cursor.
    Path,
    /// `%s`: the paths of the selected items.
    Selection,
    /// `%n`: the name of the item under the cursor.
    Name,
    /// `%b`: that name without its extension.
    Base,
    /// `%d`: the folder.
    Folder,
}

/// A piece of a word.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Part {
    Text(String),
    /// A placeholder; true: of the other panel (a capital letter).
    Value(What, bool),
}

/// The words of a command line, with their placeholders.
fn parse(line: &str) -> Result<Vec<Vec<Part>>, String> {
    split_command(line).iter().map(|word| parse_word(word)).collect()
}

fn parse_word(word: &str) -> Result<Vec<Part>, String> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            text.push(c);
            continue;
        }
        let letter = chars.next();
        let what = match letter.map(|l| l.to_ascii_lowercase()) {
            Some('%') => {
                text.push('%');
                continue;
            }
            Some('f') => What::Path,
            Some('s') => What::Selection,
            Some('n') => What::Name,
            Some('b') => What::Base,
            Some('d') => What::Folder,
            _ => {
                let mark: String = std::iter::once('%').chain(letter).collect();
                return Err(format!("“{mark}” in “{word}” is no placeholder; a percent sign is written %%"));
            }
        };
        if !text.is_empty() {
            parts.push(Part::Text(std::mem::take(&mut text)));
        }
        parts.push(Part::Value(what, letter.is_some_and(|l| l.is_ascii_uppercase())));
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    Ok(parts)
}

/// The program and its arguments for `line`, run from the panel showing
/// `here`, with `other` beside it; or why it can't run.
pub fn arguments(line: &str, here: &Place, other: &Place) -> Result<Vec<String>, String> {
    let words = parse(line)?;
    let mut all = Vec::new();
    // Values, which the user didn't write.
    let mut given: Vec<&str> = Vec::new();
    for word in &words {
        // One argument, or with %s one for each item.
        let mut made = vec![String::new()];
        for part in word {
            match part {
                Part::Text(text) => made.iter_mut().for_each(|m| m.push_str(text)),
                Part::Value(what, beside) => {
                    let (place, panel) = if *beside { (other, "The other panel") } else { (here, "The panel") };
                    let values = values(*what, place).map_err(|why| format!("{panel} {why}"))?;
                    given.extend(&values);
                    made = made.iter().flat_map(|m| values.iter().map(move |v| format!("{m}{v}"))).collect();
                }
            }
        }
        all.extend(made);
    }
    if all.first().is_none_or(|program| program.is_empty()) {
        return Err("it names no program".into());
    }
    check(&all, &given, cfg!(windows))?;
    Ok(all)
}

fn values(what: What, place: &Place) -> Result<Vec<&str>, &'static str> {
    if let Some(why) = place.unusable {
        return Err(why);
    }
    let cursor = || place.cursor.as_ref().ok_or("has no item under the cursor");
    Ok(match what {
        What::Path => vec![&cursor()?.path],
        What::Name => vec![&cursor()?.name],
        What::Base => {
            let item = cursor()?;
            let base = Path::new(&item.name).file_stem().and_then(|s| s.to_str()).filter(|_| !item.is_dir);
            vec![base.unwrap_or(&item.name)]
        }
        What::Folder => vec![place.folder.as_deref().ok_or("shows no folder")?],
        What::Selection if place.selection.is_empty() => return Err("has no item selected or under the cursor"),
        What::Selection => place.selection.iter().map(|item| item.path.as_str()).collect(),
    })
}

/// The name of a program without its folder and `.exe`, in lower case.
fn program_name(program: &str) -> String {
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program).to_lowercase();
    name.strip_suffix(".exe").map(str::to_owned).unwrap_or(name)
}

/// What Windows would not take, or cmd would take for something else.
/// `given`: the values of placeholders.
fn check(words: &[String], given: &[&str], windows: bool) -> Result<(), String> {
    if !windows {
        return Ok(());
    }
    // `cmd /c` reads its arguments as a command line: a name could run a
    // program of its own. Nothing quotes all of these reliably there.
    let scripted = program_name(&words[0]) == "cmd"
        && words[1..].iter().any(|w| w.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("/c") || s.eq_ignore_ascii_case("/k")));
    if scripted {
        if let Some(value) = given.iter().find(|v| v.contains(['&', '|', '<', '>', '^', '%', '!', '"'])) {
            return Err(format!("“{value}” can't be passed safely to cmd"));
        }
    }
    // The longest command line, with some room for quotes and spaces.
    const LONGEST: usize = 32_767;
    if words.iter().map(|w| w.encode_utf16().count() + 3).sum::<usize>() >= LONGEST {
        return Err("too many items are selected for one command line".into());
    }
    Ok(())
}

/// Runs `words` (a program and its arguments) in `folder`, and waits for its
/// end. `started` is called once it runs. With `report`, a program that ends
/// with a failure is an error, with the last line it wrote about it.
pub fn run(words: &[String], folder: Option<&str>, report: bool, started: impl FnOnce()) -> Result<(), String> {
    let program = &words[0];
    let mut command = Command::new(program);
    command.args(&words[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(folder) = folder {
        command.current_dir(folder);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // No console window for console programs; others are as always.
        command.creation_flags(CREATE_NO_WINDOW);
    }
    // A file, not a pipe: a program that outlives xcmd can go on writing.
    let mut errors = if report { tempfile::tempfile().ok() } else { None };
    if let Some(file) = errors.as_ref().and_then(|file| file.try_clone().ok()) {
        command.stderr(file);
    }
    let mut child = command.spawn().map_err(|e| not_started(program, folder, &e))?;
    // (It keeps the files given to the program open.)
    drop(command);
    started();
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() || !report {
        return Ok(());
    }
    let ending = ending(&status);
    Err(match errors.as_mut().and_then(last_line) {
        Some(line) => format!("{ending}: {line}"),
        None => ending,
    })
}

fn not_started(program: &str, folder: Option<&str>, error: &io::Error) -> String {
    if folder.is_some_and(|f| !Path::new(f).is_dir()) {
        return "its folder isn't there any more".into();
    }
    match error.kind() {
        io::ErrorKind::NotFound => {
            // Windows completes only `.exe`.
            let hint = if cfg!(windows) && Path::new(program).extension().is_none() { " (a batch file needs its extension, such as .cmd)" } else { "" };
            format!("“{program}” was not found{hint}")
        }
        // The arguments of batch files go through cmd, and std refuses
        // those it can't escape.
        io::ErrorKind::InvalidInput => format!("a value can't be passed safely to “{program}”"),
        _ => format!("could not start “{program}”: {error}"),
    }
}

fn ending(status: &ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("it ended with code {code}"),
        None => "it was stopped".into(),
    }
}

/// The last line with text in `file`, shortened to fit a message.
fn last_line(file: &mut File) -> Option<String> {
    const TAIL: u64 = 4096;
    const SHOWN: usize = 200;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL))).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line: String = text.lines().map(str::trim).rfind(|line| !line.is_empty())?.chars().filter(|c| !c.is_control()).collect();
    Some(if line.chars().count() > SHOWN { line.chars().take(SHOWN).chain(['…']).collect() } else { line })
}

/// An item `name` as listed in `folder`; in search results the name has the
/// folders to it.
pub fn place_item(folder: &str, name: &str, is_dir: bool, sep: &str) -> PlaceItem {
    PlaceItem { path: path::join(folder, name, sep), name: path::file_name(name, sep), is_dir }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn place(folder: &str, cursor: &str, selected: &[&str]) -> Place {
        let item = |name: &str| place_item(folder, name.trim_end_matches('/'), name.ends_with('/'), "/");
        let selection = if selected.is_empty() { vec![item(cursor)] } else { selected.iter().map(|n| item(n)).collect() };
        Place { folder: Some(folder.into()), cursor: Some(item(cursor)), selection, unusable: None }
    }

    fn command(text: &str) -> OwnCommand {
        OwnCommand::read_all(&toml::from_str(&format!("[[app.commands]]\nname = 'x'\n{text}")).unwrap()).remove(0)
    }

    #[test]
    fn placeholders_stay_in_their_words() {
        let (here, other) = (place("/a b", "it's & $(x).tar.gz", &["-rf", "c d"]), place("/o", "z/", &[]));
        let args = |line: &str| arguments(line, &here, &other);
        assert_eq!(args("p %f %F").unwrap(), ["p", "/a b/it's & $(x).tar.gz", "/o/z"]);
        assert_eq!(args("p %n %b %N %B").unwrap(), ["p", "it's & $(x).tar.gz", "it's & $(x).tar", "z", "z"]);
        assert_eq!(args(r#""my prog" --out=%d/%b.mp3 100%% '%D'"#).unwrap(), ["my prog", "--out=/a b/it's & $(x).tar.mp3", "100%", "/o"]);
        assert_eq!(args("p %s x").unwrap(), ["p", "/a b/-rf", "/a b/c d", "x"]);
        assert_eq!(args("p -i%s %S").unwrap(), ["p", "-i/a b/-rf", "-i/a b/c d", "/o/z"]);
        assert_eq!(args("p").unwrap(), ["p"], "nothing is added");
    }

    #[test]
    fn what_cant_run_says_why() {
        let (here, other) = (place("/a", "x", &[]), Place { folder: Some("/o".into()), ..Place::default() });
        let why = |line: &str| arguments(line, &here, &other).unwrap_err();
        assert!(why("p %TEMP%/x").starts_with("“%T” in “%TEMP%/x” is no placeholder"));
        assert!(why("p 50%").starts_with("“%” in"));
        assert_eq!(why("p %F"), "The other panel has no item under the cursor");
        assert_eq!(why("p %S"), "The other panel has no item selected or under the cursor");
        assert_eq!(why(" "), "it names no program");
        let nowhere = Place { folder: None, ..place("/a", "x", &[]) };
        assert_eq!(arguments("p %d", &nowhere, &other).unwrap_err(), "The panel shows no folder");
        let remote = Place { unusable: Some("isn't on this computer"), ..place("/a", "x", &[]) };
        assert_eq!(arguments("p %f", &remote, &other).unwrap_err(), "The panel isn't on this computer");
    }

    #[test]
    fn cmd_gets_no_names_it_could_run() {
        let words = |list: &[&str]| list.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let risky = r"C:\a&calc.txt";
        for program in ["cmd", r"C:\Windows\System32\CMD.EXE"] {
            assert!(check(&words(&[program, "/C", "type", risky]), &[risky], true).is_err());
        }
        assert!(check(&words(&["cmd", "/c", "dir&pause", r"C:\a b"]), &[r"C:\a b"], true).is_ok(), "the user's own words");
        assert!(check(&words(&["notepad", risky]), &[risky], true).is_ok(), "started without cmd");
        let long = "x".repeat(40_000);
        assert!(check(&words(&["p", &long]), &[&long], true).is_err());
        assert!(check(&words(&["p", &long]), &[&long], false).is_ok());
    }

    #[test]
    fn commands_are_read_and_offered_where_they_fit() {
        let config = "[[app.commands]]\nname = 'no line'\n[[app.commands]]\nname = 'A'\nrun = 'a %f'\n[[app.commands]]\nname = 'B'\nrun = 'b'\nin = 'terminal'\nreport = false\n";
        let commands = OwnCommand::read_all(&toml::from_str(config).unwrap());
        assert_eq!(commands.iter().map(|c| (c.name.as_str(), c.terminal, c.report)).collect::<Vec<_>>(), [("A", false, true), ("B", true, false)]);
        assert!(OwnCommand::read_all(&toml::Table::new()).is_empty());

        let (file, folder) = (place("/a", "x.JPG", &[]), place("/a", "x.jpg/", &[]));
        let fits = |text: &str| { let c = command(text); (c.fits(&file), c.fits(&folder)) };
        assert_eq!(fits("run = 'p %f'"), (true, true));
        assert_eq!(fits("run = 'p %f'\nkinds = 'files'"), (true, false));
        assert_eq!(fits("run = 'p %f'\nkinds = 'folders'"), (false, true));
        assert_eq!(fits("run = 'p %f'\nextensions = ['.jpg', 'png']"), (true, false));
        // The selection counts only for those that get it.
        let mixed = place("/a", "x.jpg", &["x.jpg", "y.txt"]);
        assert!(command("run = 'p %f'\nextensions = ['jpg']").fits(&mixed));
        assert!(!command("run = 'p %s'\nextensions = ['jpg']").fits(&mixed));
    }

    /// Not a test: a program for tests to run (see [`probe`]).
    #[test]
    fn probe_program() {
        let args: Vec<String> = std::env::args().skip_while(|a| a != "--").skip(1).collect();
        match args.split_first() {
            Some((file, rest)) if file.ends_with("probe.txt") => {
                let folder = std::env::current_dir().unwrap();
                std::fs::write(file, format!("{}\n{}", folder.display(), rest.join("\n"))).unwrap();
            }
            Some((fail, _)) if fail == "fail" => {
                eprintln!("first\nno such codec\n");
                std::process::exit(3);
            }
            _ => {}
        }
    }

    /// A command line that runs [`probe_program`] with `args`: with the path
    /// of a `probe.txt` first, it writes its folder and the other arguments
    /// there, one per line; with `fail`, it fails.
    pub(crate) fn probe(args: &str) -> String {
        let exe = std::env::current_exe().unwrap();
        format!("\"{}\" --exact own_commands::tests::probe_program --nocapture -- {args}", exe.display())
    }

    #[test]
    fn programs_get_their_arguments_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_str().unwrap();
        let out = dir.path().join("probe.txt");
        let sep = std::path::MAIN_SEPARATOR_STR;
        // (Names Windows allows.)
        let names = ["a b", "it's", "$(x)", "`x`", "a&b", "‘x’", "-rf", "%PATH%", "x^y!", "ž.txt"];
        let selection: Vec<_> = names.iter().map(|n| place_item(folder, n, false, sep)).collect();
        let here = Place { folder: Some(folder.into()), cursor: selection.first().cloned(), selection, unusable: None };
        let words = arguments(&probe("%d/probe.txt %s -n%n"), &here, &Place::default()).unwrap();
        let mut started = false;
        run(&words, Some(folder), true, || started = true).unwrap();
        assert!(started);
        let written = std::fs::read_to_string(out).unwrap();
        let mut lines = written.lines();
        assert_eq!(std::fs::canonicalize(lines.next().unwrap()).unwrap(), dir.path().canonicalize().unwrap());
        let expected: Vec<String> = names.iter().map(|n| format!("{folder}{sep}{n}")).chain(["-na b".into()]).collect();
        assert_eq!(lines.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn failures_say_what_the_program_said_last() {
        let words = arguments(&probe("fail"), &Place::default(), &Place::default()).unwrap();
        assert_eq!(run(&words, None, true, || ()).unwrap_err(), "it ended with code 3: no such codec");
        assert_eq!(run(&words, None, false, || ()), Ok(()));
        let missing = ["xcmd-no-such-program.exe".to_owned()];
        assert_eq!(run(&missing, None, false, || panic!("not started")).unwrap_err(), "“xcmd-no-such-program.exe” was not found");
        let gone = tempfile::tempdir().unwrap().path().join("gone");
        assert_eq!(run(&words, gone.to_str(), true, || ()).unwrap_err(), "its folder isn't there any more");
    }
}
