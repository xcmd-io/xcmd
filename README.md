# Cross Commander (xcmd)

A modern, cross-platform, open-source dual-pane file manager written in Rust.

* **Plugins are external processes.** Their content comes from plugins for the
  local file system, SFTP, FTP, WebDAV, SMB, Android (adb), S3, OneDrive,
  Dropbox, Google Drive, SQL Server, MariaDB / MySQL, or archives. A plugin is
  any executable speaking a small JSON-lines protocol over stdin/stdout, so
  you can write one in any language ([protocol](crates/xcmd-protocol/README.md),
  [Python example](examples/plugins/listdir/listdir.py)).
* **Fast by design.** Listings stream in batches. Revisited folders show
  their cached contents at once while they are re-read, and the fresh items
  merge in as they arrive. Only the rows on screen are laid out.
  Expensive per-file information, such as the version of a DLL or EXE, is
  fetched only for the rows you can see.
* **Simple UI with a command palette.** Press `Ctrl+Shift+P` (or `F1`) to find
  any command by typing part of its name. You don't need to learn shortcuts.

## Install

Windows x64, in PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://xcmd.io/install.ps1 | iex"
```

Linux x64 and macOS (Apple Silicon):

```sh
curl -fsSL https://xcmd.io/install.sh | sh
```

This installs xcmd and the Archives plugin: `xcmd.exe` in
`%LOCALAPPDATA%\Programs\xcmd`, or `xcmd` in `~/.local/bin`. Add other plugins
in Settings → **Plugins**. To build xcmd yourself, see
[Build and run](#build-and-run).

## Status

xcmd is in active development, and `main` is published as a prerelease after
every successful build. The desktop app has:

* two panels with tabs, bookmarks, column sets, search and filter;
* copying and moving, also between plugins (with
  [some limits](#creating-folders-renaming-and-deleting)), deleting, links,
  multi-rename, properties and permissions;
* finding files, comparing folders and files, and copying the differences;
* a viewer, a quick view and editing, also of files on servers and in archives;
* browsing, packing and extracting archives, and browsing disk images;
* a terminal, your own commands, themes and changeable keys.

The [terminal interface](#terminal-interface-early-milestone) is at an earlier
stage.

## Icons in the lists

File icons use pictograms and type-associated colors for common document,
image, media, archive, executable, source-code and configuration formats.
Some formats, including Word, Excel, Rust, C/C++ and Python, have their own
symbols; related formats can share an icon. Colors adjust for the theme.
Other files use a generic icon; folders and ZIP archives keep their own icons.
The same icons are used for local and remote files, including Find files results.
A folder that isn't on this computer (on a server, a phone, a cloud or a
network drive) has a cable under it, as a network drive has. A folder that
only groups a database's objects (Tables, Views) is an outline.
A symbolic link (or junction) has a small arrow on the icon of what it leads
to. A hard link is marked only inside a TAR archive; on a disk it is an
ordinary file.

A tab, the path above the panel and the dialogs show the icon of what they
name, as the lists do: a drive, a server, an archive, a database table, a
folder here or elsewhere.

## Terminal

The terminal line is below the panels. By default it is a separate command
input, with the active folder on the left: editing does not send anything to
the shell. Press `Enter` to run a command. The shell starts on demand and is
kept for later commands, so its variables persist. Just before each command,
its directory is changed to the folder shown in the panel. A `cd` command
navigates the originating panel if it is still in the same folder. A command
submitted while another is running waits for the next prompt; at most one
command can wait. Open the shell with `Ctrl+O` to see output or interact with
a running program; press `Ctrl+O` again to return to the panels.

Turn on **Interactive terminal line** in Settings to type directly into the
shell instead. The shell starts when the line is shown, and its output appears
there as before. Drag the gap above it to resize it by whole rows or expand
it. A long command can temporarily grow the line while it is typed.

Show or hide the line with `` Ctrl+` ``, in Settings, or from the command
palette. While shown, typing in the list goes into the command input instead
of starting a quick search (`+`, `-`, `*` and `Space` keep their usual jobs).
Click a panel to give its list the keyboard. In buffered mode `Esc` also
returns the keyboard to the list without discarding the input; in interactive
mode it goes to the shell and returns focus to the list, except in a
full-screen program. When the list has focus, `` Ctrl+` `` focuses the
command line; pressed there it hides it. `` Ctrl+` `` also hides the expanded
terminal.

Press `Ctrl+Enter` to insert the focused item's name into the terminal, or
`Ctrl+Shift+Enter` for its full path. The terminal opens if hidden. Text is
inserted literally, without shell quoting; add quotes or escapes as needed.
Full paths for items found inside archives cannot be used as shell paths.
Keyboard capture takes precedence over these shortcuts.

The expanded terminal keeps the tabs visible and shows shell output above the
cursor; use the mouse wheel to browse its buffer. Drag its top edge down to
restore the panels, or double-click it to return to one line.

In the interactive line or expanded terminal, buttons at the top right close
it, like `` Ctrl+` ``, and open it in a window of its own. Its shell goes with
it: from then on it is a
separate terminal, no longer following the panels' tabs and folders, and
the window's keys go to it while that is the active window. The terminal
below the panels is closed then; `` Ctrl+` `` opens a new one, which follows the
panels again. Several terminals can be popped out this way. Closing a
terminal's window ends its shell.

Two monochrome buttons beside pop-out and close toggle **Capture mouse** and
**Capture keyboard**, in that order. Active buttons are highlighted; all four
buttons have the same size. In the expanded
terminal and popped-out windows, the buttons sit in a top toolbar, leaving the
full width below it for terminal contents. Mouse
capture sends clicks, drags, movement and the wheel over the terminal to the
running program (using the mouse reporting mode it requests), instead of
selecting text or scrolling xcmd's terminal buffer. The buttons remain clickable.
Keyboard capture sends keys, including app shortcuts and `Esc`, to the terminal
even after clicking a panel. Hold `` Ctrl+` `` for 600 ms to toggle keyboard
capture on or off; the held chord is not sent to the shell. A short press
is sent to the terminal while captured; otherwise it keeps its usual show,
focus or hide action, on release. Capture is independent for each shell and
also available in popped-out terminals. Both modes start off.

After exiting the shell, use **Restart terminal shell** in the command
palette to start another one.

Drag with the mouse to select terminal text, including scrollback. Press
`Ctrl+C` (or `Cmd+C` on macOS) or `Ctrl+Shift+C` to copy the selection.
Copying clears the selection; `Ctrl+C` without a selection still interrupts
the running command.

In interactive mode the shell follows the active folder, and changing
directory in the shell navigates the active panel. A panel change waits for a
shell prompt if a command is running or there is unfinished input.
Synchronization resumes when an interactive program such as Midnight
Commander exits back to the prompt.
Local and SSH shells keep
their buffers when switching panels or connections. Terminal input is disabled
at the local drives root, the SFTP connections root, and in places whose plugin
has no shell, such as S3 and archives.

For SFTP, the plugin opens an SSH PTY on the authenticated connection used
for browsing, with the same host, port, username, credentials, and approved
host key. Each saved connection has its own terminal. The application uses
a generic plugin-shell protocol; SSH configuration and authentication stay
inside the plugin. Changing a connection's configuration selects a new shell.
**Restart terminal shell** restarts only the currently selected shell.
Remote Bash and local or remote Zsh use a quiet key binding for automatic
directory changes: they do not echo `cd` commands or add them to shell
history. They reserve `Esc [ 9001 ~` in the line editor. If the binding
cannot be installed, the shell warns and falls back to visible commands.
Other remote shells still use visible directory-change commands.
Local PowerShell also changes directory quietly when PSReadLine is available;
it reserves `Ctrl+Alt+F12` for synchronization. If PSReadLine is unavailable,
the shell warns and falls back to visible commands.

SSH terminal integration supports Unix servers with bash, zsh, fish, or a
POSIX shell. It loads the account's usual shell configuration and uses
temporary startup files, removed when the shell exits. The server must allow
PTYs and command execution and provide `base64` and `mktemp`; SFTP-only
accounts may refuse the shell. Remote Windows shells are not yet supported.

Windows uses PowerShell by default. On Linux and macOS xcmd uses `$SHELL`.
To choose a different supported shell, set `XCMD_SHELL` before starting xcmd
to the executable name or path: PowerShell or cmd.exe on Windows; bash, zsh
or fish on Linux and macOS.
Shell prompt integration requires `base64` on Unix.

## Search and filter

In a list, just start typing a name (or press `Ctrl+S` first): a box opens
over the footer, in **Search** mode, and the cursor jumps to the first item
that matches.
Press `Ctrl+F` (or click the mode label at the left of the box) for
**Filter** mode: the same text, but now the list shows only the items
that match, and the box says how many (`12 of 340 shown`). `Ctrl+S` (or
a click on the label) goes back to searching, and the filter goes. `Ctrl+F`
in the list opens the box in Filter mode straight away.

**What matches** is read the same way in both modes (and in Find files):

* text matches the start of the name, ignoring letter case and
  diacritics: `zl` finds `Žltý.txt`, `rep.p` finds `rep.pdf`;
* with `*` (any characters) or `?` (one character) in it, it is a pattern
  for the whole name, as everywhere else: `*.cs` finds `abc.cs` but not
  `abc.csproj` (`*.cs*` finds both), `a*.txt` text files starting with
  `a`, `*port*` names with `port` anywhere, `*.` names without an
  extension (`Makefile`). Search mode, which jumps as you type, also
  takes a pattern's start, so the cursor already moves on `*.c` on the
  way to `*.cs`;
* `;` separates several (`*.jpg; *.png`), and a name that ends with `/`
  matches only folders (`build/`; `\` alone: every folder), the others
  files and folders alike (`*.rs; docs/`: names ending with `.rs`, and
  folders starting with `docs`);
* text starting with `/` is a regular expression, as in `less`
  ([Rust regex syntax](https://docs.rs/regex/latest/regex/#syntax)),
  matched anywhere in the name: `/^img_\d+`, `/\.(jpg|png)$`. Letter case
  is ignored unless the expression has a capital letter (smart case, like
  `less -i`); diacritics count. Delete the `/` and it is text again.
  While it isn't valid yet (an open `(`), the box says so;
* after a `|`, names to leave out, read the same way and separated by
  spaces or `;`: `*.rs | test`, `| *.bak *.tmp` (nothing before the `|`:
  every other name). After a regular expression, put a space on each side
  of the `|` (` | `), since `|` belongs to its syntax. To look for a name
  with a `|` in it, type `?` for it.

`+`, `-`, `*` and `Space` keep their meaning as the first key (select by
pattern, invert, select), so start `*.txt` with `?` (`?*.txt`). After the
first key they are just characters, as in `my-notes`.

While the box is open:

* `←` `→`, `Ctrl+←` `→` (by word), `Home`, `End` move in the text; with
  `Shift` they select. `Ctrl+A` selects all of it. With the mouse, click to
  place the cursor, drag to select, double-click to select all. Typing
  replaces the selection; `Ctrl+C` / `Ctrl+X` copy / cut it;
* `Backspace` / `Del` delete the selection or the character before / after
  the cursor (never a file; `Shift+Del` cuts the text), `Ctrl+Backspace` /
  `Ctrl+Del` the word. An empty box stays open, so pressing `Backspace`
  once too often never takes you up a folder;
* `↓` / `↑`: searching, the next / previous match (a regular expression
  finds the next match after the cursor, as in `less`); filtering, the
  next / previous item shown;
* `Insert` selects or deselects the item and you go on typing, so *type,
  Ins, ↓, Ins* selects several;
* `Enter`: searching, opens the item; filtering, closes the box and keeps
  the filter (a second `Enter` opens the item);
* `Esc`: searching, closes the box, leaving the cursor where it is;
  filtering, also removes the filter;
* any other key (`Tab`, `F5`, `Ctrl+A`, `F8`…) or a click closes the box,
  keeping a filter, and does its usual job on the item found.

If nothing matches, the box says so in red and the cursor stays. In a
folder that is still being read, the search is checked again as items
arrive.

**A filter you keep** (`Enter`, or any key that acts on the list, so
filtering `*.jpg` then `Ctrl+A` and `F5` copies just those) shows in the
footer (`Filter "*.jpg": 12 of 340 shown`), and the tab shows a funnel
instead of its folder icon. Click the footer or press `Ctrl+F` to change
it. In the list, `Esc` deselects everything, or if nothing is selected
clears the filter. Going to another folder clears it; reading the folder
again keeps it. Typing in a filtered list searches among the items shown.

Commands only ever act on what you can see: items the filter hides are
deselected, and `Ctrl+A` selects only the items shown.

## Find files

`Alt+F7` (or **Find files…** in the command palette) opens the Find files
dialog for the active tab, as `F7` opens New folder's; the list goes on
showing the folder until a search starts. The search covers the tab's
folder (shown at the top, under **Search in**) and everything below it,
with every plugin (local files, SFTP, S3, an open ZIP), since it reads
folders the way the panels do. Each tab has a dialog of its own:
`Alt+F7` with it open brings it to the front. While items are selected,
**Only the selected items** (under the folder, checked then) searches
just those: the selected files (and folders) are found if they match,
and the selected folders (and archives) are searched inside. In a
search's results, that searches the items found and selected.

**Names** start out as the names searched for last. The ▾ at its right end
lists the last 20, newest first; `↓` / `↑` in the field go down and up that
list. `Shift+Del` in the open list removes the name it shows as
current.
Names are read exactly as by the filter (see
[Search and filter](#search-and-filter)): `rep` finds names starting with
`rep`, `*rep*` names with `rep` anywhere, `*.cs` names ending with `.cs`
(not `.csproj`), `*.rs; *.toml` either, `build/`
folders only, `/regex` a regular expression. After a `|` come names to
leave out (`*.rs | target/ .git`), and folders left out aren't searched at
all. Nothing is left out unless you say so. An empty field finds
everything.

**Containing** finds files with this text in them (empty: any content).
The toggles at the field's right end set how it is matched: **Aa** match
case (`Alt+C`), **ab** whole words (`Alt+W`), **.\*** a regular
expression (`Alt+R`), as in the viewer's search. **Not containing**, under it, finds the files without
the text instead. The text is looked for in UTF-8,
UTF-16 (both byte orders) and, when it isn't plain ASCII, Windows-1252 and
Windows-1250 too. Folders don't match when there is text to look for. It
works with any plugin that can read files, and inside archives; files
that can't be read are counted with the folders that couldn't.

**Find**:

* **Files** and **Folders**: what to find (at least one of them);
* **In archives**: ZIP, 7z, RAR, TAR, GZ, XZ, BZ2 and ZST files and ISO images found are searched too, as folders. Each
  is read by its provider, as when you open it with `Ctrl+PgDn`, so this
  works with any plugin that can read files. Archives inside archives
  aren't opened;
* **In links**: folders that are symbolic links (or junctions)
  are searched too. A folder is never searched twice, so links can't make
  a search go round in circles;
* **Levels below**, at the row's right end, limits the search to a number
  of levels below the folder (`0`: only the folder itself).

**Size and date**, a line under them, opens (or closes) two more rows, and
says what they are set to (`at least 10 MB, any time`), so a limit is
never out of sight: **Size**, at least / at most a number, with its unit
(bytes, KB, MB, GB or TB) chosen at the field's end (folders have none,
so a size finds files only), and **Modified**, within the last *n*
minutes, hours, days or weeks, or more than that ago. Hidden items are
found when the panels show them (`Ctrl+H`).

What is wrong with a field is said under it. **Reset**, at the left of
the buttons, puts everything back as when the dialog first opens. Press
`Enter` (or **Find**); `Esc` (or **Cancel**) closes the dialog. Find
closes it too, and the items found go straight into the tab's list, as
they are found, each named with its folder (`src\app.rs`). The tab then
looks as it does with a filter on: a funnel for its icon and the name of
the folder searched, with the number found in its top right corner.
Its footer says what was searched for and how far the search got:
`Find “*.rs | target/” · files only · at least 10 KB: 12 found, done
(click to change)`, or `searching src\deep…`, or `stopped`. Items that
couldn't be read don't stop the search; their count follows, and
pointing at the footer lists them.

A click on the footer, or `Alt+F7`, opens the dialog again with the
search as it was, to change it; the items found stay until another
search starts. In the list, `Esc` (with nothing selected and no filter)
stops a search that is still running, and then goes back to the folder
searched. So does `Backspace`, `..`, or going to any folder.

A search is a place in the tab's history, as a folder is: going on from
its items to a folder and then back (`Alt+←`) shows the same items again,
as they were, without searching again. They are kept with the folders'
listings, so after a while (or after many folders) they can be let go
of; going back then says so, with a **Search again** button (or
`Ctrl+R`). Searching again keeps its place in the history; a new search,
or a changed one, is a new place, after the folder (or search) it started
from.

Everything works on the items found as on a folder's, except `Enter`, which
goes to the item: its folder, with the cursor on it. `Shift+Enter` opens a
file found with the system's app (a folder found: the tab goes into it),
`F3` / `F4` view and edit, the
selection, quick search, the filter and sorting work as usual, and so do
copy, move, delete and rename. An operation on items in several folders
is sent once for each folder. Copies and moves put them all into the
destination folder itself, unless **Keep their folders** (`Alt+K`) is
checked in their window (offered when some of them are in folders below
the searched one): then each goes to its path from the searched
folder (`dest\src\app\pack.rs`), and the folders on the way are created,
or merged into if they are there. If items would share a name without
their folders, the window lists them and copies nothing. A file inside a
selected folder goes once, with the folder; a move leaves the folders the
items came from in place. The window remembers the choice. `Ctrl+←` / `Ctrl+→` towards the other panel
shows the item's folder there instead (an item inside an archive: the archive).

Items found inside an archive are named through it
(`src\data.zip\docs\readme.txt`). `Enter` (or `Shift+Enter`) on one opens
the archive in the tab, at the item. They can't be copied, moved,
deleted, renamed, viewed or edited from the search results: open the
archive to do that. `Ctrl+R` searches again. A search
stops after a million results. Running searches are listed among the
background tasks, where they can be stopped too.

## Opening files

`Enter` or a double-click opens a recognized archive (by its name) as a
folder, as `Ctrl+PgDn` does, and any other file with the app your system
uses for that kind of file (`Shift+Enter` opens any file so, an
archive too), as Explorer, Finder or your desktop's file manager
would: documents in their app, programs are started. On Windows, a file
type with no app gets the usual "How do you want to open this file?"
window. On Linux xcmd uses `xdg-open` (or `gio open`), on macOS `open`.
The file's folder is the app's working folder. If a file can't be opened,
xcmd says why in the status bar.

`Ctrl+PgDn` opens a folder or uses an installed container plugin to browse a
file as an archive (see [ZIP archives](#zip-archives-in-development)), also
one found only by its first bytes; with no plugin for it, xcmd offers one the
release has or reports that it cannot open it. To open an archive with the
system's app instead, use `Shift+Enter`.

For plugins whose paths are local files (`"local":true` in their
`hello`, see [the protocol](crates/xcmd-protocol/README.md#hello--handshake-always-first-id-0))
the file itself is opened. A file of another plugin (SFTP, S3, an entry of a
ZIP archive) is downloaded to a temporary copy first, which is opened, and
saving the copy writes it back, as for [editing](#editing-files).

## Editing files

**`F4`** opens the file under the cursor in your editor. Choose it in
Settings, *General*, *Editor*: a command line, in which `%f` stands for the
file (without `%f` the file is added at the end), such as
`"C:\Program Files\Notepad++\notepad++.exe" -multiInst %f` or
`code --new-window`. Quotes keep spaces in a word; there are no escapes, so
Windows paths are written as they are. On Windows a program such as VS Code's
`code` is named with its extension (`code.cmd`). Empty, it is the system's
text editor: Notepad on Windows, the default text editor on macOS (`open -t`),
on Linux the first of GNOME Text Editor, gedit, Kate, KWrite, Mousepad, Xed,
Pluma, FeatherPad or Geany found, or else `xdg-open`. The **▾** after the
field lists the editors found on this computer (such as VS Code, Notepad++,
Sublime Text or Zed, and **System default**): picking one fills in its
command line, which you can then change.

A local file is edited in place. A file of another plugin is downloaded to a
temporary copy (a background task, which can be cancelled), and the editor
opens the copy. Each time you save it, xcmd writes it back:

* to a plugin that can write files (SFTP, S3), only if the file is still as
  it was when it was downloaded or last written back. xcmd then reads it
  back to check it;
* into a ZIP archive, as any other edit of the archive (see
  [ZIP archives](#zip-archives-in-development)), only if the entry still
  holds the bytes it was downloaded with.

So if someone else changed the file meanwhile, it is not overwritten: the
status bar says it couldn't be saved, and your changes stay in the copy. A
save that leaves the copy as it was sends nothing. Files of plugins that
can't write, and of archives that can't be edited, open as copies whose
changes can't be saved, and saving says so.

**`Shift+F4`** asks for the name of a file to edit in the panel's folder,
starting from the name of the file under the cursor, and creates it empty if
there is none, as in Total Commander. A file that is already there is
edited as it is. In folders of plugins that can write, the plugin creates
the file only if it isn't there; in a ZIP archive, it is added by an edit of
the archive. Where files can't be written back, there is nothing to create
them with, and `Shift+F4` says so.

`F4` or `Enter` on a file that already has a copy opens that copy again,
with your changes. The copies are kept for as long as xcmd runs, in
`xcmd-edit-<process id>` in the system's temporary folder. When xcmd quits
they are deleted, except those with changes that were not written back:
xcmd then prints where they are.

## Your own commands

Give a command line a name, and xcmd runs it on what the panels show: from
the command palette (*Run: …*), with a key of its own, or from the context
menu. *New command…* in the command palette makes one; Settings, *Commands*
lists them. There `Enter` or a click changes a command, `Alt+↑` and `Alt+↓`
move it, `Delete` deletes it, and **⋯** has all of these and *Duplicate…*.

The form shows what the command would run now, one argument a line, or what
is wrong with it. **%** beside the command line inserts a placeholder. A key
that another command has is taken from it, after asking.

Commands are kept in the settings file (its place is in Settings,
*General*), and can be written there by hand, also while xcmd runs. xcmd
leaves what it doesn't know there as it is:

```toml
[[app.commands]]
name = "Compare in WinMerge"
run = '"C:\Program Files\WinMerge\WinMergeU.exe" %f %F'
kinds = "files"
menu = true
keys = ["Shift+F11"]

[[app.commands]]
name = "Open folder in VS Code"
run = "code.cmd %d"
```

In the line, small letters stand for the active panel and capitals for the
other one:

* `%f` `%F`: the item under the cursor, with its full path
* `%s` `%S`: the selected items, one argument each, with their full paths;
  without a selection, the item under the cursor
* `%n` `%N`: the name of the item under the cursor; `%b` `%B`: that name
  without its extension
* `%d` `%D`: the panel's folder
* `%%`: a percent sign

Placeholders need no quotes: a name with spaces or `&` stays one argument.
Quotes keep spaces in your own words, as in the editor's command line. The
program is started directly in the panel's folder, without a shell, so pipes
and variables don't work; on Windows a batch file is named with its
extension. Avoid putting placeholders into the script of a shell
(`sh -c "… %f"`, `powershell -Command …`): the shell reads names in it as part
of the script. For `cmd /c`, xcmd refuses names that would be risky.

A command can be only for files or for folders (`kinds = "files"` or
`"folders"`), and for some extensions (`extensions = ["jpg", "png"]`): it is
offered only there. It can start in another folder than the panel's
(`folder = "%D"`). *Say when it fails* turned off (`report = false`) is for
programs that end with an error code when all is well. In the context menu,
more than five commands are in a submenu, and commands without items (`%d`
alone) are also in the menu of the list's empty area. Commands need files of
this computer: they aren't offered on servers and in archives.

## Viewing files

**`F3`** shows the file under the cursor in a viewer window of its own,
which keeps showing that file. **`Shift+F3`** opens the *quick view*
instead: the viewer takes the place of the other panel's list and shows
whatever is under the cursor as you move it. The list and the viewer are
drawn as one panel, with the splitter between them. `Shift+F3` again, `Esc` or
the ✕ closes it, and the panel's list is back as it was. With the quick
view open, `F3` (or its ⧉ button) moves its file into a window.

The keyboard stays in the list while the quick view follows it; `Tab`
moves the keyboard into the viewer and back. Anything that uses the covered
panel (a click on its tabs, `Ctrl+U`, its drive menu…) closes the quick
view first.

The viewer shows **Text** (`1` or `T`), **Hex** (`2` or `H`), **Image**
(`3` or `I`), or **Table** for CSV files. The initial mode is chosen from the
start of the file: images (PNG,
JPEG, GIF, WebP, BMP, ICO, SVG) as images, text in UTF-8, UTF-16 (with or
without a byte order mark) or Windows-1252, and anything else as hex. A
mode you pick stays for the files of the same kind that follow. CSV files
default to Table mode when no applicable mode was picked; Table mode applies
only to CSV files. `W` wraps long lines in Text mode.

CSV files open in **Table** mode by default, with the first record as column
headers. Comma, semicolon and tab separators are detected automatically; use
the **Separator** button in the status bar to choose one explicitly or return
to automatic detection. The table uses the same grid as database tables:
select and copy cells, resize, reorder or hide columns, and open a cell below
the table with Enter or in a window with F3. Click a column header to sort;
Shift-click adds another sort column. CSV sorting compares decoded text
lexically, with missing fields treated as empty. Small files already cached by
the viewer are reused; otherwise sorting reads the file. Files up to 4 MiB
use an in-memory sort index, unless it exceeds 16 MiB; larger
files and indexes use a temporary disk-backed index. Temporary files contain
CSV values and are removed when the sort is closed. The grid shows progress
until the sorted rows are ready. A single cell is copied in full;
multi-cell copies use bounded previews for long values and include only rows
currently cached by the grid.

Scroll bars navigate large tables; jumping to the end may take time while
records are read. The encoding button also applies to the table. Select
**Text** (`1` or `T`) to view the original file or search it. Table parsing
supports quoted and multiline fields; malformed records, records over 16 MiB
and records with more than 16,384 fields are reported as errors without
changing the file.

A compressed stream (gzip, xz, bzip2, zstd: whatever an archive plugin opens that holds
one file), recognized by its first bytes whatever its name, shows what it
holds: decompressed by that plugin, at most 256 MB of it, and then shown
as text or a picture as any file would be. The status bar says so, in
place of the size (*Gzip stream · 1.2 KB → 14 KB*). **Hex** shows the compressed bytes as stored;
**Text** or **Image** goes back to what they hold. An archive of several files
(ZIP, 7z, RAR, TAR, or a TAR in a stream) shows what files it holds, a line
each (at most 5,000; the status bar counts them), and **Enter** opens it as a folder in the side with
the list, as Enter on it there would. This works for a table's cells too:
a value made with SQL Server's `COMPRESS()` is gzip.

Next to **Wrap**, **Format** (`F`) pretty-prints JSON, XML, HTML, CSS,
JavaScript/JSX and TypeScript/TSX in Text mode.
It adds display-only line breaks and two-space indentation, keeping existing
line breaks and carrying indentation across them. Formatting and wrapping
can be toggled independently; turning Format off restores the original view.
The file is never rewritten, and selections, search and copying still refer
to the original bytes (copied text does not include the added formatting).
Quoted strings and attributes, XML comments/CDATA, and HTML `script`, `style`,
`pre` and `textarea` contents are preserved. CSS strings, comments and
parenthesized/bracketed content (such as data URLs and selectors) are protected
from inserted line breaks. Script formatting indents blocks and separates
statements while preserving strings, comments, template literals and regular
expressions. JSX elements are indented while text and embedded expressions
are kept intact. Formatting is incremental and
bounded, not a whole-file conversion: a jump ahead may show **Formatting…**
while preceding blocks establish the indentation state. Very deep content
has bounded display indentation. Format is disabled for other file types
and for Hex/Image mode.

Text mode colors code with the TextMate grammars VS Code uses (run by
[irosashi](https://github.com/frostybee/irosashi), with the Dark+ and Light+
colors made readable on the viewer's background). The language is found
from the file name, or from the first line (`#!/usr/bin/env node`,
`<?xml …?>`). JSON, HTML, XML, JavaScript/JSX, TypeScript/TSX, Java, C#,
Rust, Smithy, CSS and Markdown are among the more than 200 languages included.
The footer shows the selected language; click it or press `L` to choose another,
return to automatic detection, or turn highlighting off with Plain Text. The
menu lists languages by their usual names and can be searched by name or
grammar ID; use the wheel or arrow and Page Up/Down keys to navigate. A manual
choice applies to the current file; the next file is detected automatically.
Coloring never holds up the viewer: it is done on a thread of its own, and
the lines on screen stay plain until their colors are ready. Lines over
32 KB aren't colored.

An image is fitted to the view (small ones aren't enlarged). The wheel
zooms where the mouse is, `+` and `-` zoom, `0` fits it again, `Z` shows it
at 100 % (one pixel of the image on one pixel of the screen), and a
double-click switches between fitting and 100 %. Drag a zoomed image, or
use the arrow keys, to move it. Images are decoded on a thread of their
own, only the one the cursor stops on when moving through many, turned
upright as their EXIF orientation says, and scaled down to what the
graphics card takes. The last four local images decoded stay, so going back
to one shows it at once. Files over 256 MB aren't decoded. SVGs are rasterized
at the current zoom level, up to the texture-size limit; embedded images are
supported, but external image files are not loaded.

The viewer has a cursor. `← → ↑ ↓ PgUp PgDn Home End` move it (`Home` and
`End`: the start and end of the line; `Ctrl+Home`, `Ctrl+End`: of the
file; `Ctrl+← →`: by words, in Hex by groups of 8 bytes), and with `Shift`
they select. A click puts the cursor there, `Shift+click` selects to it,
dragging selects, a double-click selects a word and a triple-click the
line's text, without its line end (in Hex, the row). `Ctrl+A` selects everything and `Ctrl+C` copies the
selection, up to 64 MB, read on the viewer's thread like everything else. In Hex the cursor
moves a byte at a time; what is copied are the hex digits (`41 42 FF`), or
the text when the selection was made in the characters' column. `Esc`
drops the selection, and pressed again closes the viewer. The wheel, the
scrollbar and `Ctrl+↑ ↓` scroll without moving the cursor; `Shift`+wheel
scrolls lines that aren't wrapped sideways. So does the middle button (sideways
only while there is the horizontal scrollbar): held
and moved away from where it was pressed, it scrolls that way, faster the
further the mouse goes, until it is let go; clicked without moving, it keeps
scrolling until the next click or key (`Esc` only stops it). It does the
same when comparing files, both sides together.

**Search** (`Ctrl+F`, `F7` or `/`, in Text and Hex) opens a bar at the bottom of
the viewer, filled with the selection if there is a short one. It searches
as you type, from where the cursor was; `Enter`, `F3` or `↓` finds the next
match, `Shift+Enter`, `Shift+F3` or `↑` the one before, going round the end
(or the start) of the file once. The toggles at the field's right end are
the same as in Find files' Containing: case doesn't matter unless **Aa**
(`Alt+C`) is on, **ab** (`Alt+W`) finds the text only as a whole word (not
for bytes). The text is looked for in the file's encoding (so UTF-16 and
Windows-1252 files are searched as text too); in Hex, hex digits
(`41 42 FF`) look for those bytes. With **.\*** (`Alt+R`) the text is a
regular expression (Rust's `regex` syntax): `^` and `$` match at the start
and end of lines (`\r\n` too), `\w`, `\d` and the like know Unicode, also
in UTF-16 and Windows-1252 files, which are matched as text. In Hex a
regular expression is matched against the bytes: `.` is any byte, `\xDE` a
byte value. A match runs at most 64 KB past the megabyte it starts in.
The bar remembers its text and options when it is closed; with a short
selection, it opens with that (escaped, for a regular expression). The match is selected, and the other
matches on screen are marked. `Tab` gives the keyboard back to the text
with the bar staying (`F3` still finds the next one), `Esc` closes it.
Searches run on a thread of their own, a megabyte at a time, so the file is
never read whole and a long search shows how far it got; what they read
also counts the file's lines, so after searching through a large file its
line numbers are exact.

**Go to** (`Ctrl+G`) asks where: a line number (`120 000`), an offset
(`0x1F00`; in Hex any number is a hex offset) or a percentage (`50%`). The
cursor goes there, with the view round it. Lines are counted from what has
already been read, on the search thread, showing how far it got; what
it counts makes the line numbers exact from then on. A line past the end
goes to the last line and says how many there are.

The **encoding** in the footer (in Text) is a button: it, or `E`, opens a
menu to read the file in another encoding: UTF-8, UTF-16 LE or BE, Windows-1252 (Western),
Windows-1250, ISO-8859-2 and DOS 852 (Central European), Windows-1251 and
KOI8-R (Cyrillic), or DOS 437. A choice stays for the files that follow
(the footer shows it with a dot) until **Automatic** is chosen again.
Search looks for text in the encoding chosen.

After the encoding, the footer shows how the lines end: **CRLF**, **LF**, or
**Mixed** when both are there. A large file is read only as far as it is
viewed, so till then this is of the part read.

Text and hex views read 64 KB blocks where you look
(and one more on each side), on a thread of its own, so a 20 GB log opens
as fast as a small file, and `End` shows its last lines at once. The
scrollbar is estimated from the lines in the blocks read so far and gets
more precise as you read on; line numbers show as `~48 200` until
everything before them has been read. Files up to 4 MB are read to the end
in the background, so for them the numbers are exact. A viewed file can
still be renamed or deleted (on Windows too).

The viewer notices when a local file changes: it looks at its size and
modification time every second. A file that grew (a log being written)
keeps what was read of it, and if its end was on screen the view follows
the new lines, as `tail -f` does. A file that was rewritten or replaced
(an editor saving it) is read again, keeping the place as far as it goes,
and the footer says "The file changed"; a deleted one stays on screen,
saying so, until it comes back. Files of plugins (ZIP, S3, SFTP) aren't
watched.

The viewer also supports S3 and other plugins that advertise `read`. Remote
reads use a version token so changes are reported rather than mixing bytes
from different versions. Image mode reads the whole image up to its size limit.

### Comparing files

In directory compare mode (`Shift+F2`), **F3** opens the selected pair in a
comparison viewer: the left file is *before*, the right file *after*. A file
present on only one side is opened in the ordinary viewer instead, also when
F3 is pressed on the blank row on the other side.

**`Shift+F3`** on a pair of files in compare mode compares them in the
panels instead: the left file where the left list was and the right one
where the right list was, as one panel split at the splitter (which still
resizes them). `Esc`, `Shift+F3` again or its ✕ closes it and the lists are
back, still compared; `F3` or its ⧉ moves it into a window. While it is
open, commands that need a list (and a click on a tab) close it first. On a
file on one side only, `Shift+F3` shows it the same way, its lines all new
(or all deleted), the other side empty ("Not on this side"), and compare mode
goes on below it.

**`Ctrl+F3`** compares two files in a window, and **`Ctrl+Shift+F3`** in the
panels (as `F3` and `Shift+F3` do in compare mode; both are also in the
command palette). Which files, the first way that fits:

1. two files selected in the active panel (the one higher in the list is
   *before*);
2. a file selected in each panel;
3. a file selected in the active panel and the file of the same name in the
   other panel;
4. the file under the cursor in the active panel and the file of the same
   name in the other panel (in compare mode, the pair under the cursor);
5. the file under the cursor in each panel.

From both panels, the left panel's file is *before*. A name matches exactly,
or else the one file whose name differs only in case. `Ctrl+Shift+F3` again closes the comparison in the panels, and
`Ctrl+F3` there moves it into a window. **`Ctrl+U`** swaps the sides (the
left file becomes *after*); in the panels it swaps the panels too, so each
file stays below its own panel's tab. **`Ctrl+R`** reads both files again
and compares them, keeping the place (in the panels, instead of refreshing
the lists). Local files are compared again by themselves when they change;
files of plugins only this way.

**`Alt+↓`** / **`Alt+↑`** (or `N` / `Shift+N`, or ↓ ↑ in the bar, after the counts) go to the
next / previous change: a run of rows that aren't the same. Its first row
comes a third of the way down, the active side's cursor goes to its first
line there, and the bar says which it is ("Change 2 of 5"); past the last
(or before the first) it says "No later change" ("No earlier change"), and
the button that has nowhere to go is grayed out. They go from the cursor
(of the active side): the next change is the first one starting below its
line, the previous one the last starting above it (so with the cursor in a
change, `Alt+↓` goes past it and `Alt+↑` to its start). The bar also says
"Change 2 of 5" while the cursor is in a change.

**Text** and **Hex** offer **Side by side** and **Inline** layouts. Matching
lines stay aligned; removed lines are marked `−`, added lines `+`. Side by
side, a line on one side only has a hatched blank row on the other. Changed
lines alike enough are paired, and the words that changed in them are
highlighted more strongly (also inline, and following the *Ignore* options).
Inline
shows the removed lines before the added lines in each changed group. Hex
compares 16-byte rows; its bar says *Identical*, or from which byte the
files differ ("First difference at byte 1 234 (0x4D2)"). Scrolling and the Text/Hex/Image, Wrap and Format
controls are shared. Each side has its own status bar, as the viewer has
(its encoding, a button there, its line ends, of the whole file once it is
compared, and its size), and below both a bar says how
many rows are new, deleted, changed and the same. In Text, that bar has
*Ignore:* *Line ends* (on: `CRLF` and `LF` are the same), *Whitespace*
(spaces and tabs anywhere in a line) and *Case*; they are remembered for the
next comparisons. Each side has its own scrollbars, kept in step with the
other side's; the right side's vertical one also marks where the changes are
(red removed, green added), and a click on a mark goes there. Side by side,
each side shows as much of its lines as fits, also when wrapped (a row is
then as tall as its longer side). Inline in the panels there is no splitter. **Image** always shows both images side by side, with
the usual per-image zoom and pan.

The single toolbar shows both names (`a.txt ↔ b.txt`, or one name if they
are the same; in a window also their folders, a shared one once), the active
file's in the text color; hovering shows both paths. Then come **Side by
side** and **Inline**, followed by the ordinary viewer's controls. Click a
side or press `Tab` to switch the active file.

**Format** (`F`) also changes what is compared: the formatted display lines
are compared, so differences removed by formatting no longer appear as
changes. Turning it off compares the original display lines again. Neither
file is rewritten. Click a side or press `Tab` to choose where selection,
copy, search (`/`, `Ctrl+F`, `F7`), Go to and encoding changes apply; copying
still returns that side's original bytes.

Unlike the ordinary lazy single-file viewer, building a text/hex diff reads
both files in the background and retains their display lines and alignment
in memory. Switching modes or formatting rebuilds the comparison; changes
to local files also trigger a rebuild. Opening and comparison errors are
shown rather than treating an unreadable file as an empty one. Files larger
than 64 MB (16 MB in Hex) aren't compared. Finding the fewest differences
may take at most 3 seconds; for huge files that are mostly different, the
rest is then paired up roughly (still correct, just not the smallest), and
the bar says *Roughly*.

## Selecting

Commands that work on items, such as Copy and Delete, act on the selected
items, or, if nothing is selected, on the item under the cursor. Selected items are
shown in the accent color on a light band with a bar at the left;
neighboring selected items share one band and one bar. The cursor is an
outline, so the two never look alike, and the bar stays visible when the
cursor is on a selected item. The footer shows how many items
are selected and their size.

* `Insert` selects or deselects the item under the cursor and moves down;
  `Space` does the same without moving, and on a folder it also calculates
  the folder's size, as in Total Commander.
* `Shift` with the arrow keys, `PgUp`, `PgDn`, `Home` or `End` selects
  everything from where you started to the cursor, or deselects it if you
  started on a selected item. `Shift+click` does the same with the mouse,
  `Ctrl+click` selects or deselects one item.
* `Ctrl+A` selects everything, `Ctrl+Shift+A` or `Esc` nothing, `*`
  swaps selected and unselected.
* `+` and `-` select and deselect by pattern, in a small window that shows
  how many items match: `*.txt`, `report-??.pdf`, several separated by `;`
  (`*.jpg; *.png`). Patterns match files and folders; end one with `/` to
  match folders only (`build*/`). `*.*` means everything.

Going to another folder clears the selection; refreshing keeps it.
Local folders update by themselves: what other programs add, change or
delete in them shows within about 2 seconds, also while another window has
the focus (not while xcmd is minimized). The cursor, the selection and the
rows in view stay where they are, and it waits while a mouse button is down
or a menu is open. In a folder of more than 2,000 items, a file that only
grows shows its new size with the next item added or removed there. Folders
on network drives are read again when you come back to xcmd from another
program; remote and archive folders, and search results, are left as they
are. `Ctrl+R` refreshes the active panel.

## Comparing folders

`Shift+F2` (or *Compare folders* in the command palette) compares the folders
of the two panels: they are listed side by side as a diff, the left folder
being *before* and the right one *after*. `Shift+F2` again ends it. The two
panels are drawn joined, as one, with both their tabs active.

* Both panels list the same rows. An item that is only on one side has a
  hatched blank row on the other: marked `−` (deleted) and tinted red when it
  is only on the left, `+` (new) and green when it is only on the right.
* An item on both sides is marked `~` (changed) when its size or modification
  time differs; the cells that differ are highlighted, and the newer time is
  drawn stronger. Times up to 2 seconds apart count as the same (FAT keeps
  times in 2-second steps); *Ignore 1 h* in the compare bar also lets times
  exactly an hour apart count as the same (daylight saving time). S3 and
  other plugins that can't keep a file's time give a copy the time it was
  made, so a newer file of the same size there counts as the same (`Space`
  tells for certain). A folder
  on both sides counts as the same until its contents are compared, or
  until sizes added up show it differs (a remembered size, shown dimmed, is
  only compared with another remembered one).
* `Alt+↓` / `Alt+↑` move the cursor to the next / previous file that
  differs (new, deleted or changed), passing folders and files that are the
  same; past the last (first) one a note says there is none. Outside compare
  mode `Alt+↑` goes to the parent folder, as before.
* `Space` on an item that is on both sides compares its contents (and
  selects it, as usual); `Alt+Shift+Enter` compares the pairs with a selected
  item on either side, or else all of them (not those already compared).
  Files are compared byte by byte, up to the first difference; files of
  different sizes differ without being read. Folders are compared all the
  way down, hidden items included: both trees are read first, so their sizes
  on both sides show growing and are soon whole (as with `Space` elsewhere),
  and a folder shows `≠` as soon as an item is found on one side only or
  with another size; then the files of the same size are read, the smallest
  first. A folder on one side only has its size added up. Links to folders
  are not followed: they count as files of no bytes, and a link on one side
  with a folder on the other differs. The result shows next to
  the marker: `≡` the same contents, `≠` different (for folders, how many
  items differ is announced), `…` being compared, `?` not compared (the
  reason shows when the mouse is over the row). Items with the same contents
  count as the same even if their times differ (that cell is then lightly
  highlighted), and items with different contents as changed even if their
  sizes and times are the same. Comparisons run in the background, listed
  among the background tasks, where they can be stopped; going to another
  folder stops them. What was found is kept until the items change or
  `Ctrl+R` reads the folders again.
* Names are paired as the plugins compare them: ignoring case unless both
  tell `a.txt` from `A.TXT`, and composed (`é` written either way is the same
  name). Names that stand for two items on one side once case is ignored are
  marked `!` and not paired. A file and a folder of the same name are two
  items.
* While a folder is still being read, its `−` and `+` rows are dimmed and not
  counted; a folder that can't be read (other than one that isn't there)
  marks nothing as deleted or new.
* There is one cursor, on the same row in both panels (it can rest on a blank
  row), one scroll position, one sort order and one filter. `Tab` switches
  panels as usual; selections are each panel's own.
* `Enter` on a folder (on either side, also on its blank row) opens it in
  both panels; a panel whose folder doesn't have it says *Not on this side*.
  `Backspace` goes up in both. From the compared folders too, if they have
  the same name (two copies of one tree): their parents are compared then.
  Otherwise it ends compare mode, and neither panel moves. `Alt+←` and
  `Alt+→` move both panels through their histories together while both
  places are below the compared folders, at the same place there.
* Copying, deleting and the other commands work as usual; the panels are
  compared again as they change. Copying or moving into a folder that is
  not on the other side creates it first (the dialog says so). *Compare: select differences* selects, on
  each side, what is only there or newer there (items that differ only in
  size are left out).
* **Copy →** and **← Copy** in the bar (*Compare: copy differences to the
  right* / *to the left* in the command palette) bring one side up to date
  with the other: the selected items, or else all, with everything in their
  folders, hidden items included. A window opens, compares both sides all
  the way down, and shows how much is new, newer at the source, newer at the
  target, or changed without the times telling which is newer; the first two
  are checked. *List them* shows the files. Enter copies, without asking about
  files that are there: one that is no longer as it was compared is left as
  it is, and counted at the end. **Nothing is ever deleted.** Folders that
  can't be read, symbolic links, and a file and a folder of the same name are
  left out, and listed. Copying again after stopping copies the rest. It works
  between any two plugins, but not into an open archive.
* `F3` compares the selected files in the [comparison viewer](#comparing-files),
  including a file present on only one side; `Shift+F3` on a pair of files
  compares them in the panels. Ordinary F3 outside compare
  mode and `Shift+F3` quick view keep their usual behavior.
* The bar at the bottom of the joined panels shows how many items are new,
  deleted, changed and the same, *Only differences* (hides the items that are
  the same) and *Ignore 1 h*, and × to end compare mode.
* Compare mode also ends when either panel goes anywhere else (the path bar,
  bookmarks, the drive menu, the history out of the compared folders, the
  terminal), shows another tab,
  or the quick view opens, and on `Esc` once `Esc` has nothing else to do (no
  search box, selection or filter). `Ctrl+U` swaps the panels and keeps
  comparing: the left one is then *before*.

## Creating folders, renaming and deleting

Right-click a file or folder for commands such as Open, Copy, Move, Rename,
Delete and Properties. Right-click a marked item to act on the marked items;
right-click an unmarked item to clear the marks and act on that item. Open,
View, Edit and Rename use the clicked item. Right-click empty list space for
panel commands, including New folder, Paste and Refresh.
On Windows, Shift+right-click a local file or folder to open its system
context menu for that item. Shift+click still selects a range.

Right-click a text field (in a dialog, the path, a search box) for Cut, Copy,
Paste and Select all. A right-click in selected text keeps it selected.

* **New folder (`F7`):** opens a small window showing the full path of the
  folder it will create in. Type a name and press Enter. Use `/` (or `\` on
  Windows) to create folders inside folders in one go, e.g. `src/util`. If
  the cursor is on a file or folder, its name (a file's without the
  extension) is filled in and selected, so you can use it or just type over
  it. If the folder already
  exists, the cursor goes to it.

  `F7` in another folder opens another window; in the same folder it brings
  that folder's window back. On Windows these windows stay in front of xcmd
  but not of other programs, and are minimized with it. On systems that
  can't open a second window they appear inside the main window.
* **Rename (`F2`):** opens a small window showing the full
  path of the item, with its name ready to edit and the part before the
  extension selected. Press `F2` in it to select the whole
  name, then just the extension. Enter renames; Escape cancels. An existing
  item is never replaced.
* **Create symbolic link (`Ctrl+Shift+F5`) and Create hard link:** a link
  to the item under the cursor (or the one selected), in the other panel's
  folder, under the item's name; or, when the other panel shows no folder
  of the same plugin or the same folder, beside the item as `name (link)`.
  The window shows what the link points to; type its name and press Enter.
  An existing item is never replaced. A symbolic link points to the item's
  full path. Hard links are for files only, on the same drive. On Windows,
  symbolic links need Developer Mode (or running as administrator). Both
  are in the command palette; the symbolic one also in an item's context
  menu. Plugins offer them by announcing `symlink` and `hardlink`; the local
  plugin does.
* **Multi-rename (`Ctrl+M`):** new names for the selected items (or, with
  nothing selected, all the panel shows) from a pattern, in a window that
  shows every item's new name as you type, and what is wrong with it.

  * **New name** and **Extension** are templates: `[N]` the name without
    its extension, `[E]` the extension, `[N2-5]`, `[N3]`, `[N-4,2]`
    (2 characters from the 4th from the end) and `[N3-]` parts of the name
    (also `[E…]`), `[P]` the folder's name, `[C]` a counter (`[C:3]` with
    3 digits, `[C10+5:3]` from 10 in steps of 5), `[U]`, `[L]`, `[F]` what
    follows in upper, lower or title case and `[n]` unchanged again, and
    `[=key]` the value of any column the plugin has: `[=modified]` (as
    `2026-12-03`, or `[=modified:YYYYMMDD_hhmmss]`), `[=size]` (`[=size:h]`
    for `1.2 MB`), `[=version]`… `[[` is a `[`.
  * **Find** and **Replace with** change the result (with *Regular
    expression*, `$1` in Replace is the first group), in the name only or
    *in the extension too*; **Case** last of all.
  * The counter counts the items in the panel's order; drag rows (or
    `Alt+↑` / `Alt+↓`) to change it. Double-click a row (or `F2`) to type its
    new name by hand (`Delete` goes back to the pattern's); `Space` ticks or
    unticks it.
  * Rename stays disabled while any new name is a problem: one the plugin
    doesn't accept, two items with the same new name, or a name an item not
    renamed already has. *Untick N problem rows* leaves those out. Swapping
    names (`a`→`b`, `b`→`a`) is fine: such items go through a temporary
    name. An existing item is never replaced.
  * Save the fields as a **preset**; the last fields used come back next
    time.

  The renames run in the same window, with Stop. Where a rename can't be
  done, it asks: Try again or Skip (and the renames that needed it are
  skipped too). Inside an archive, all are renamed at once, or none.

  Every batch is written to `multi-rename.log` (next to the settings) as it
  runs. **`Ctrl+Shift+M`** undoes the last one, and the command palette
  lists the last ten (*Undo multi-rename of …*): the window opens with each
  item's name before as its new name, checked like any other, so whatever
  changed since shows up first. A batch interrupted by a crash can be undone
  too, temporary names included.

* **Delete (`F8` or `Del`):** moves the selected items (or else the item
  under the cursor) to the Recycle
  Bin (on macOS and Linux, the Trash) after you confirm. **`Shift+F8` or
  `Shift+Del`** deletes it permanently instead. The window shows the full
  path and, once you confirm, the progress: how many items and bytes are
  done, and what is being deleted. You can keep working, or press Stop.
  If something needs a decision (a read-only file, a file in use, a drive
  without a Recycle Bin, such as a network or USB drive), the window asks,
  with "Skip" as the default; tick "Do the same for the rest" to answer once
  for all. Deleting never follows links or junctions into other folders.
  Running deletions are also listed with the background tasks in the status
  bar.
* **Copy (`F5`) and Move (`F6`):** copy or move the selected items (or else
  the item under the cursor) to the folder shown in the other panel. The
  window shows what is copied, in full, and the destination folder, which you
  can change (also to a path relative to the current folder); a single item
  can be given another name there: the window opens in that name field,
  with the part before the extension selected (`F2` selects the whole
  name, then the extension), and `Shift+Tab` goes to the folder. Enter
  starts. If a name is taken, the
  window shows both items' size and date and asks: Overwrite (the default,
  so `F5`, Enter, Enter copies over what is there), Overwrite if older, or
  Skip; tick "Do the same for the rest" to answer once for all. Folders
  that exist on both sides are merged. A file and a folder of the same name
  can't replace each other: Keep both (the copy becomes `report (2).pdf`)
  or Skip (the default). Copying into the same folder makes a
  copy next to the original, without asking. A folder is never copied into
  itself.

  **`Shift+F5`** and **`Shift+F6`** do the same with the item's own folder
  as the destination: `Shift+F5` makes a copy under another name, and
  `Shift+F6` renames (and, if you change the folder too, moves).

  When a folder is renamed or moved in xcmd (with `F2`, `Shift+F6`, `F6` or
  multi-rename), tabs showing it or a folder in it go on there, and so do
  the places in their histories.

  Progress is shown in bytes, with the file being copied; Stop works at any
  time, also inside a large file. A file is written under a temporary name
  and renamed into place when complete, so an existing file is only ever
  replaced by a complete copy and nothing half-copied is left behind.
  Files and new folders keep their modification times, permissions and
  attributes; files also what the system keeps beside them: alternate data
  streams on Windows (such as the mark of a downloaded file), extended
  attributes on macOS (such as Finder's tags). An encrypted file that can't
  stay encrypted where it goes is asked about. Links are copied as
  links. Moving within a drive just renames; across drives each item is
  copied and its original deleted only once all of it was copied. When done,
  the destination panel shows what arrived (a single item under the cursor);
  moved items leave the source panel as each one finishes.

  Between different plugins, `F5` copies files and folders to a local folder
  or a plugin supporting staged writes (such as S3). The destination must be
  absolute. Folders that exist on both sides are merged, and a file that is
  there already is asked about as above; a file and a folder of the same name
  can only be skipped. On a plugin, a file is replaced only if it doesn't
  change meanwhile. Files for a server are first handed to its plugin (the
  window says "Preparing"), and the bar then follows the upload.
  A failed or stopped folder copy may leave completed items
  at the destination. Into an open archive, existing items are refused.
  Moves from local files (on Windows, Linux and macOS), writable archives and
  plugins supporting conditional source removal (S3, SFTP, FTP, WebDAV, SMB,
  Android and the cloud drives) copy first and then remove the source; if removal fails, the copies remain and source removal may be
  partial. Local-source moves check the copied sources before removing them.
  An item in which anything was skipped stays whole at the source.
  Within one server or drive (SFTP, FTP, WebDAV, SMB, Android, cloud
  drives) only the skipped files stay.
  If a source change is detected, the move reports an error. Temporary staged sources
  are normally removed or restored; if restoration fails, their paths are
  reported for recovery. Between plugins, modification times are kept where the
  destination can set them. Not yet supported between plugins: other moves,
  symbolic links, drag and drop, and keeping permissions and attributes.
* **Drag and drop:** drag an item, or the selection (drag one of the
  selected items), onto the other panel, onto a folder in either list
  (`..` included), or onto a tab: the Copy window opens with that folder
  as the destination, or with `Shift` held at the drop the Move window.
  Enter starts. The folder it would go into is marked while you drag, and a
  label at the pointer says what will happen; `Esc` cancels the drag, so
  nothing is dropped when you let go. Files dragged in from
  Explorer or another program can be dropped onto a panel to copy them
  into its folder. On Windows and macOS, items dragged out of the xcmd
  window go on as a normal drag of the system: drop them into Explorer or
  Finder, onto the desktop or into any program that takes files. That
  copies too, unless you hold `Shift` (a move); the program you drop into
  does the work and shows its own progress, and xcmd reads the folder
  again afterwards. (Not yet on Linux.)
* **Folder sizes:** `Alt+Shift+Enter` (or *Calculate folder sizes* in the
  command palette) adds up what is in the selected folders, or in every
  folder shown if none are selected; `Space` does it for the folder under
  the cursor. The total so far shows in the Size column with `…` while it is
  added up. The sizes sort by Size and count in the footer's size of the
  selection, and they stay while you are in the folder (finished ones are
  also kept when you come back). Leaving the folder stops the calculation;
  it shows among the background tasks, where it can be stopped too.
* **Cached folder sizes:** xcmd remembers the folder sizes it added up,
  including those of the folders inside them (on the local file system)
  and those compare mode found, so entering a folder shows its folders'
  sizes at once. A remembered size is dimmed and in italics, hovering it
  says how long ago it was calculated, and a selection total that includes
  one is shown as `≈`. `Space` or `Alt+Shift+Enter` calculates it again;
  `Ctrl+R` forgets the remembered sizes in the folder. Copying, moving,
  deleting, renaming and creating items in xcmd forget the sizes they make
  wrong, as does a folder whose listing no longer adds up to its remembered
  total; changes made outside xcmd can still leave a remembered size out of
  date. Sizes are remembered only while xcmd runs (up to 100,000 folders).
* **Clipboard:** `Ctrl+C` puts the selected items (or the one under the
  cursor) on the clipboard as files, the way Explorer does, and `Ctrl+X`
  cuts them: paste them in Explorer, on the desktop or in any program that
  takes files. They stay on the clipboard after xcmd quits. `Ctrl+V` (on
  Windows also `Shift+Insert`) pastes files copied or cut in Explorer, or in xcmd, into
  the active panel's folder: it starts at once, as in Explorer, with the
  usual progress window and questions about names that are taken. Cut
  files are moved, and the clipboard is emptied afterwards. When items cut
  in xcmd are pasted elsewhere, their folder is read again as soon as you
  come back to xcmd. (On Windows `Ctrl+Insert` copies too. In the search box these
  keys copy, cut and paste its text.)
  * **macOS:** the same with `Cmd`, with Finder. Finder has no cut for
    files: items cut in xcmd are moved when pasted back in xcmd, and copied
    when pasted in Finder. `Cmd+Option+V` moves what is on the clipboard,
    as in Finder.
  * **Linux:** files go both ways with GNOME Files, Dolphin, Thunar, Nemo,
    Caja and PCManFM, cut ones too, and as paths into terminals and
    editors. On Wayland this uses the compositor's data-control protocol
    where there is one (KDE, wlroots compositors), and the X11 clipboard
    elsewhere (GNOME, and X11 itself). On the X11 clipboard, files copied
    in xcmd are gone from it when xcmd quits, unless a clipboard manager
    keeps them. `Ctrl+V` pastes files when the clipboard has their paths as
    text too, as file managers put them; otherwise use *Paste files from
    clipboard* in the command palette.
* **One drive at a time:** copies, moves and deletions that touch the same
  drive run one after another, in the order they were started, as two at
  once would only slow each other down; operations on different drives
  run side by side. One that waits says which drive it waits for, in its
  window and under Tasks, and can be stopped while it waits.

### Properties and permissions (`Alt+Enter`)

`Alt+Enter` (on macOS also `Cmd+I`) opens **Properties** for the selected
items, or the one under the cursor. The window doesn't block xcmd, and
several can be open. *Change attributes…* in the command palette opens it on
the Attributes or Permissions tab.

* **General:** the type, every column of the item, the folders' sizes and
  what they hold (added up as the window opens), and for several items how
  many files and folders and their total size. Every plugin has it.
* The other tabs come from the plugin: **Attributes** (Windows: Read-only,
  Hidden, System, Archive, Not content indexed; macOS: Hidden and Locked),
  **Permissions** (Unix: a grid of read/write/execute for owner, group and
  others, the special bits, octal or `rw-r--r--`, the owner and the group;
  Windows: who has which access, shown, with **Open system properties…**
  to change it on Windows' Security tab), **Times** (Created, Modified,
  Accessed; the dropdown after each date sets it to Now, the moment you
  press OK, or to another of the item's dates as it was), and **S3**
  (storage class, content type and the other headers, metadata, tags, ETag).
* **Several items:** a value they share is shown; one that differs is
  *mixed*, an empty field or a checkbox with a dash. Left alone, each item
  keeps its own. Changes are relative: ticking Read-only on items with
  different attributes changes only that one; ticking a permission box adds
  that bit and leaves the others as each item has them. The **As text**
  field also takes a change like `chmod`'s: `u+x,go-w`.
* **Dates:** type one (`2026-12-10 22:29`), press *Now*, or pick *Each
  item's own modified* (or created…), so each item gets its own other date.
* The line above the buttons says what will change. **OK** applies and
  closes, **Apply** applies and stays, `Escape` closes without changing
  anything; `↺` beside a field puts its value back.
* **Inside folders:** *Also change everything inside the selected folders*
  applies what can be applied inside (attributes, permissions, owners), each
  folder after its contents. Links are changed themselves, never what they
  point to. For Unix permissions you can also set one mode for files and
  one for folders (`644` and `755`), with execute only where it already was
  (`chmod X`).
* **What can't be undone is asked first**, in the window, with the number
  of items: a change inside folders, and on S3 a change that copies each
  object onto itself (all but tags), which changes its Last modified and
  keeps the old version in a versioned bucket. Everything else is applied
  at once, and **`Ctrl+Z`** puts back what the last change replaced.
* **Inside archives:** ZIP, 7z and TAR (also `.tar.gz`, `.tar.xz`, `.tar.bz2`, `.tar.zst`…) show and
  change each entry's Modified, and Permissions and Hidden where the format
  stores them; the archive is rewritten once and written back, as for any
  other change inside it. RAR entries are shown only.
* A plugin that can only set modification times (`mtime`) gets an editable
  Modified; one without properties shows the General tab.

All these windows work the same way. They don't block xcmd, and each stays tied
to its folder or item, so you can keep browsing. `Tab` moves between the
name and the buttons. A nested name like `src/util` is spelled out under the
field before you create it.

In every dialog, `Alt` and a letter go to a field (or check a checkbox).
Hold `Alt` for a moment and each shows its key beside it, as a small
keycap; the keys are the same in every language. Tooltips show the keys
they name as keycaps too. In Copy and Move, `Alt+T` is **To folder** and `Alt+N`
the name there; in a question about a name clash, `Alt+D` checks **Do the
same for the rest**; a plugin's form gives each field a letter of its own
name, and each section of it one that opens or closes it. (In a field with a ▾,
`↓` lists what can be picked.) In Find files: `Alt+N` Names, `Alt+T` Containing, `Alt+X` Not
containing, `Alt+O` Only the selected items, `Alt+F` Files, `Alt+D`
Folders, `Alt+A` In archives, `Alt+L` In links, `Alt+V` Levels below,
`Alt+S` Size and date (opening it, to at least), `Alt+M` Modified (and
`Alt+C`, `Alt+W`, `Alt+R` Containing's toggles).

Names are checked as you type, using the plugin's rules (on Windows: no
`<>:"/\|?*`, no names like `CON` or `nul.txt`, no trailing dot or space).
If the plugin still refuses a name, the window stays open so
you can fix it.

## Columns

Plugins decide which columns a panel has. They declare them, with a key,
label and type, in their `hello` reply, and send raw values that xcmd
formats by type: sizes as "1.2 MB", dates in local time, versions sorted
part by part. The local plugin's columns are Name, Ext, Version (for
executables, read only for rows on screen; hidden until you show it), Size,
Modified and Attributes (hidden until you show it: `rahs` on Windows,
`rwxr-xr-x` elsewhere; SFTP has it too). A plugin's
top level can have columns of its own: the drives list Label, Type, Size and
Free (on Windows), SFTP's connections Address and Server key (trusted yet or
not), S3's profiles Region and Endpoint. Names are
shown without their extension while the Ext column is visible; folders and
dot-files are never split. Click a column header to sort by it, or use the
palette's "Sort by …" commands. When a panel gets narrower, the Name column
gives up its room first, down to 100 px; past that the columns are wider than
the panel and scroll sideways, with a bar under the rows: the wheel with
`Shift`, a touchpad, `←` / `→` (as in Total Commander) or the bar. Columns
never disappear on their own. See [the protocol](crates/xcmd-protocol/README.md#columns).

You choose which columns are shown, in what order and how wide:

* **Show or hide** a column: right-click the column header and tick it, or
  use the palette's "Show … column" / "Hide … column". Name is always shown.
  Hidden lazy columns (Version) cost nothing: they aren't read. A panel can
  still be sorted by a hidden column.
* **Resize** a column: drag the gap between two headers. Each gap belongs to
  the column on its side away from Name, since Name takes the room the others
  leave. Double-click the gap for the plugin's width again. `Esc` while
  dragging puts back the width it had.
* **Move** a column: drag its header sideways (Name too). The column, values
  and all, follows the pointer and the others slide aside, as tabs do.
  `Esc` while dragging puts it back in its place.
* **Settings → Panels → Columns** sets up the columns of any plugin, in any
  of its column sets: pick the plugin and the set, then show or hide each
  column with its switch (Name's is locked on), and move it with the ↑ ↓
  shown after its name while the pointer is on its row, or `Alt+↑` /
  `Alt+↓` on its switch. For a plugin whose top level has columns of its own
  (drives, connections), the set picker offers **Top level** first, above
  the sets. Every installed plugin is listed, and ZIP's columns can be set
  up with no archive open. For a plugin that didn't start, or that isn't
  installed but has column settings saved, it says why: its columns are
  known once it runs. "Column settings…" in the header's right-click menu
  opens it at that tab's plugin and set. **↺** after the set's buttons
  (shown once its columns differ), or "Reset columns" in the header menu or
  palette, brings back the plugin's own columns.

### Column sets

A plugin can have several column setups, called column sets (Total
Commander's custom column views): its default set, and sets you name, such
as "Compact" with only Name and Size, or "DLLs" with Version. Each tab shows
one; a new tab shows the set of the tab it was opened from.

* **Make** a set in Settings → Panels → Columns, as a copy of the set shown
  there, or with the palette's "New column set…", as a copy of the set the
  tab shows, which the tab then shows. Then hide, move or resize its columns.
* **Pick** the set a tab shows: right-click the column header (once there
  are sets of your own), or use the palette's "Column set: …". The settings
  only set sets up; they don't change what a tab shows.
* **Rename** or **delete** a set in the settings, or the set the tab shows
  with the palette. Deleting asks first; tabs showing a deleted set show the
  default set.

Changing columns changes the set the tab shows, in every tab showing it:
widths belong to the set, so for different widths in the two panels, use
two sets. Sets belong to the plugin, and all ZIP archives share theirs. A
tab that goes into a plugin without a set by its set's name shows that
plugin's default set, and its own set again once it is back.

A plugin's top level, where it has columns of its own (the drives, SFTP's
connections, S3's profiles), has no sets: every tab shows the same columns
there, whatever its set, and its own set again in any folder. Changing
columns there changes those; "Top level" in Settings → Panels → Columns
sets them up too, and can't be the name of a set.

Column settings are saved in `settings.toml`: per plugin, the default set
as `columns`, named sets under `column_sets` and the top level's columns as
`top_columns`, keys in display order, `-`
for hidden and `:width` for a width you set; each tab's set with the tab:

```toml
[plugin.local]
columns = "name ext size:84 modified:140 -version"

[plugin.local.column_sets]
Compact = "name size -ext -modified -version"
DLLs = "name version:110 size -ext -modified"
```

A column a plugin adds later shows as the plugin declares it, after the
column it follows; settings for a column a plugin no longer has are kept.

## Panel width

Drag the gap between the two panels to make one wider than the other;
double-click the gap to make them equal again. The width is remembered.

## Tabs

Each panel can have several tabs. Each tab keeps its own folder, cursor,
sort order and scroll position. The tab strip above each panel is always
shown. Tabs keep their natural width; when they don't fit, scroll arrows
appear at both ends of the strip, as in Firefox. Click an arrow to scroll by
about one tab, or hold it to keep scrolling. The mouse wheel also scrolls
the strip, and the current tab is kept in view. Click a tab to switch to it, click × or middle-click it to
close it, and click + (or press `Ctrl+T`) for a new tab. `Ctrl+↑` opens the folder under the cursor in
a new tab and switches to it. Middle-clicking a folder opens it in a
background tab, as in a browser; `Shift`+middle-click switches to it. Closing a tab you just opened, before switching to another one,
takes you back to the tab you opened it from (so `Ctrl+T`, `Ctrl+W` changes nothing). Open tabs, with their sort order, are saved and restored on the
next start; background tabs read their folder only when you first switch
to them.

`Ctrl+←` and `Ctrl+→` work as in Total Commander. Pointing at the other
panel, they open the folder under the cursor there (`..`: the parent
folder), or the current folder if the cursor is on a file. Pointing at the
panel you're in, they show the other panel's folder in it.

Each tab remembers the folders it showed: `Alt+←` and `Alt+→` (or the
mouse's back and forward buttons) go back and forward, with the cursor on
the item it was on. `Alt+↓` (*Folder history…* in the command palette) lists
them, the latest at the top: ↑ ↓ and `Enter`, or a click, go straight to one,
and the others stay in the history. (In compare mode and in lists you put in
order, `Alt+↓` has another job.) The last 20 places each way are saved with
the tab and are back on the next start; so are those of a tab closed and
opened again. Searches and folders inside archives aren't saved.

Drag a tab to move it: the other tabs slide aside to show where it will go,
and dragging near either end of the strip scrolls it. Drop it on the other
panel's tab strip to move it there, with its folder, sort order and
selection. `Esc` puts it back. `Ctrl+Shift+PgUp` / `Ctrl+Shift+PgDn` move the
current tab left / right, and the palette has *Move tab to other panel*.

## Drives

The icon at the left of a panel's path is a button: it opens a menu of the
places to start from, and the place you choose is shown in the panel's
current tab. Right after a tab strip's **+**
is **▾**, as in Windows Terminal: it opens the same menu, but the place you
choose opens in a new tab, added at the end as **+** adds one (a new tab
from the path's icon, with `Ctrl`, goes next to the current one).

The menu is a tree: a node per plugin, and **Bookmarks** last (see
[Bookmarks](#bookmarks)). Only the node
the panel is in starts expanded; click a node's chevron (or press `→` / `←`)
to expand or collapse it. A plugin with no places has no chevron, and one
that failed to answer shows its error beside its name.
The local plugin offers the drives on Windows (`C:\` *Windows*,
`D:\` *USB Drive*, `Z:\` *\\nas\share*…); on Linux and macOS `/`, the home
folder and mounted volumes. The S3 plugin offers AWS profiles, and SFTP
offers saved connections. Click the name of the **Drives**, **AWS S3**, or
**SFTP** node (or press `Enter` on it) to open that plugin's root, even when
its list is empty.

Each place has the icon of what it is: a drive, a USB stick, a network
drive, a disc, the home folder, a server (a saved connection), an AWS
profile or cloud account, or an Android device. The panel's list of drives,
connections or bookmarks shows the same icons, and so do tabs, the path and
dialogs. A bookmark is a folder, unless it is of one of these places.

`Alt+F1` and
`Alt+F2` open the menu of the left and right panel under the path's icon, as
in Total Commander.
These roots use the empty path; their tabs show the same names and icons as
their menu headings (drive, bucket, and terminal, respectively).
The menu grows to fit its entries, up to the available window height below
the pane header; longer lists scroll.
Hover over a shortened name or label to see its full text.

The place the panel is in is lit when the menu opens. `↑` `↓` `Home` `End` move through the rows
shown, `→` on an expanded node goes to its first row and `←` on a row goes
back to its node; `Enter` (or a click) chooses the place: in the
current tab when the menu came from the path's icon, in a new tab when it
came from ▾. `Ctrl+Enter` or `Ctrl+click` does the other; a middle-click
always opens a new tab. Typing the first letter of a name chooses it at once (`d`
for `D:\`), even in a collapsed node; if several start with it, each press
lights the next, expanding its node. `Esc`,
`Tab` or a click elsewhere closes the menu. The places are asked for again
each time it opens (a stick may have been plugged in), and what was there
before is shown meanwhile. `Shift+Enter` shows the lit place in the other
panel instead.

### Bookmarks

Bookmarks are folders you go back to, in any plugin: a local folder, a
folder on an SFTP server, an S3 prefix. They come last in the drive menu,
under **Bookmarks**, each with where it is. `Ctrl+D` opens the menu with the first
bookmark lit, as Total Commander's directory hotlist does; choose one as you
would a drive, by letter, with the arrows, or with a click.

To add one, press `Ctrl+Shift+D` or choose **Add bookmark…** at the end of
the menu's bookmarks: a form asks for its **Name**, its **Plugin** (with
that plugin's icon) and its **Folder**, filled in with the folder the panel
shows and its plugin. The name follows the folder (its last part) until you
type one.

Choose the name of the **Bookmarks** node (or press `Enter` on it) to open
the **Bookmarks** location in the tab: a folder per bookmark, with where it
is, in the bookmarks' own order (no column is sorted). A click on a header
sorts by that column, as anywhere; on **Name** a third click goes back to
the bookmarks' own order (A to Z, Z to A, your order). `Alt+↑` / `Alt+↓` move the bookmark at
the cursor up or down the list (sorted by a column, the list goes back to
the bookmarks' order so you see the move). There `Enter` goes to a bookmark (in the same tab; `Alt+←` comes back),
`F2` opens it in the same form, to change its name, plugin or folder,
`F8` or `Delete` removes it (only the bookmark, no folder),
and `F7` adds one, filled in with the other panel's folder. Commands for
files (copy, view, edit…) don't apply there. The command palette has *Go to bookmark:
…* for each. A bookmark whose plugin isn't available is shown dimmed and
says why. Folders inside archives can't be bookmarked.

Bookmarks are kept in the settings file, in order, as `[[app.bookmarks]]`
tables with a `name`, a `plugin` (`local`, `s3`, `sftp`) and a `path`.

## Themes and settings

xcmd prefers installed system fonts (Segoe UI and Consolas on Windows) and
keeps egui's bundled fonts as fallbacks. Text is still rendered with egui's
grayscale antialiasing, not Windows ClearType.

xcmd includes four **dark** themes (Midnight, Graphite, Forest and the classic
blue/cyan/yellow **Norton Commander**) and three **light** themes (Daylight,
Sand and Mint). Midnight and Daylight are the defaults. Every
built-in theme keeps text at 4.5:1, and icons and borders at 3:1, against
what they are drawn on; for that, Midnight's and Daylight's accents and
Midnight's active border were adjusted very slightly.

Settings → **Appearance** has three radio buttons, one above the other:
**System**, **Light** and **Dark**. Under each is a row of previews, each a
miniature of the panels in a theme's colors; a row too long for the window
wraps onto another line:

* **System**: one preview, your light theme on the left half and your dark
  theme on the right (whether the system is light or dark now is beside the
  button), and **+ New theme**. New theme opens a copy of the theme xcmd
  shows now in the theme editor, where **Based on** makes it light or dark.
  **Create** puts it in your themes folder and chooses it; **Cancel** leaves
  nothing behind.
* **Light** and **Dark**: the themes of that kind, built-in ones first, then
  your own. Your choice is ringed and has a check in its top-left corner.

**Click** a preview to make it your light or dark theme: like every other
setting, it applies and saves at once. Choosing a theme never changes the
mode: a dark theme chosen in Light mode shows in System's preview and is used
when you switch to dark. From the keyboard, **Tab** moves between the three
groups (mode, light themes, dark themes). **Up** and **Down** move between the
mode's radio buttons; in a row of themes, **Left** and **Right** move along it,
and **Up** and **Down** go to whatever is above or below. **Home** and **End** go
to a group's ends, and **Enter** or **Space** choose.

Under the themes, the **More contrast** switch shows every theme, built-in
or your own, in a more-contrast variant worked out from it: text, selected
text, errors and the accent reach 7:1 (WCAG AAA) on the background, the
panel and the selection, and muted text 6:1; borders reach 3:1, the active
panel's border, icons and the compare colors 4.5:1, and disabled controls
3:1; the selection is opaque and a little stronger, tints are half as strong
again, and focus rings are wider. Each color only gets lighter or darker,
keeping its hue, so a theme still looks like itself; the previews show the
variant while it is on. The switch turns it on always (`more_contrast =
true` in `settings.toml`); on macOS and Linux it is also on while the system
asks for it (**Increase contrast**, or the desktop's high-contrast setting),
and then the switch shows on, dimmed, and says why. (On Windows, a Windows
contrast theme takes the place of all themes instead.)

Settings → **Text** has **Zoom**, which sizes everything: the panels, menus and dialogs.
It is one box: **−**, the percentage (type it, or press **Up** and **Down**
in it), **% ▾** for common ones (80 % to 200 %), and **+** (10 % steps);
**↺** after it, shown once it is changed, goes back to 100 %; `Ctrl++`, `Ctrl+-`, `Ctrl+0` and
`Ctrl`+wheel work anywhere.

**File-list font** changes only the file lists, on top of the zoom. Its menu
lists **System default** and every installed font family. Type in it to search,
switch on **Monospace only** for fixed-width fonts, and press **Enter** for the
first match. The size goes from 8 to 48 points in 0.5-point steps, in the same kind of
box: **−**, the size (typed, or **Up** and **Down**), **+**. A small file list under the setting shows the font in your
theme, and while the menu is open, the font under the pointer. **↺** after
the size goes back to System default at 13.5 points. Changes apply and save
immediately; file rows grow to fit the chosen font.

By default xcmd **follows the system**, including
changes while running, using your chosen light and dark themes. The command palette's
`Theme: follow system / light / dark` and `Toggle light / dark theme` commands
use those same choices.
The choice, whether hidden files are shown, the zoom level, the panel width, the open tabs, the
columns, the editor, the window's size, position and maximized state, and the Settings window's size are saved in `settings.toml`:

* Windows: `%APPDATA%\xcmd\settings.toml`
* macOS: `~/Library/Application Support/xcmd/settings.toml`
* Linux: `$XDG_CONFIG_HOME/xcmd/settings.toml` (default `~/.config/xcmd/`)

Settings → General shows the file's path at the top; the folder button beside
it opens its folder in the active panel with the cursor on the file.

**Portable mode:** with an empty file `xcmd.portable` next to xcmd, it keeps
everything in its own folder, to run from a USB drive or a synced folder:
settings, themes, multi-rename.log and caches in `data/` (caches in
`data/cache/`), and plugin packages in `plugins/`. Updates and plugin
installs stay in the folder, and it stores no absolute path, so the folder
can move. xcmd tells its plugins through `XCMD_CONFIG_DIR` (the `data/`
folder), which the shells of its terminals don't get, so an xcmd started there
uses its own settings. Settings → About says **Portable** and where. On a
read-only folder it runs with what it can read and saves, installs and
updates nothing. Saved passwords are kept in the folder too (`data/secrets/`),
encrypted with a master password (Argon2id, XChaCha20-Poly1305): the first
plugin to save one asks xcmd to set it, with **Don't save passwords**
instead; xcmd asks for it once a session, when a plugin first needs a saved
password, and gives the plugins only the key it derives. If it is forgotten,
the passwords saved with it are lost. Settings → Plugins has **Change master
password**, **Forget saved passwords** and **Lock now** (or **Save
passwords**, when turned off).

Application settings live in `[app]`; plugin-owned configuration lives in
`[plugin.<plugin-id>]`, including each plugin's column preferences alongside
its other configuration. Saving application settings preserves plugin
configuration. Updates are locked and written atomically. Malformed TOML is
reported and is not overwritten.

**Your own themes** live in a `themes` folder next to `settings.toml`. Every
`.toml` file there is a theme and shows under Light or Dark. The folder doesn't
exist until it is needed (your first new or added theme, or **Show**), and is
created with a `README.txt` on the format. Settings → Appearance shows its
path at the top; the folder button beside it opens it in the active panel. While
Settings is open, the folder is checked every second: new, changed and removed
files show at once, and a chosen theme follows its file. A file that isn't a
valid theme is listed under the themes with the reason, and **Show** shows it
in the active panel. If your chosen theme's
file goes away or breaks, the built-in theme is used instead. Theme files
dropped on the Settings window are copied into the folder, named after their
theme (with " 2" and so on if that name is taken); while you drag them over
it, **+ New theme** shows **Drop to add**. The folder's files follow
their themes' names: renaming a theme in the theme editor renames its file
when you save, and a chosen theme stays chosen. Your themes live only there: `settings.toml` names a chosen one by its file
name (`dark_theme_file`, `light_theme_file`). An older setting with a full
path to a theme file elsewhere is moved over once at startup: the file is
copied into the folder, named after its theme, and the original stays.

**Your own themes** (the ones from the folder) can be edited, found and deleted:

* They have a pencil in their preview's bottom-right corner. Click it,
  **double-click** the preview, press **F4** on it, or choose **Edit theme**
  from its right-click menu: it opens in the theme editor.
* **Show file** in its menu shows its file in the active panel, in the themes
  folder: to back it up, or to send it to someone (dropping it on their
  Settings window adds it).
* Click the **×** in the top-right corner (shown while the pointer or the
  keyboard is on the preview), press **Delete** on it, or choose **Delete**
  from its menu: its file moves to the Recycle Bin or Trash, after asking, so
  it can be restored. If it was your theme, your built-in theme of that kind
  is used again.

**The theme editor** is a window of its own. While it is open, xcmd is painted
in the theme being edited, and closing it without saving goes back.

* **Simple**: pick an **Accent** and a **Background**. The panels, popups,
  borders, selection, selected text and active border are worked out from
  them. Selected text is kept readable on the selection.
* **All colors**: every color, grouped, each with a color picker, its hex
  value, and ↺ to go back to the base theme's. A color that Simple works out
  but that you set here is left alone by Simple from then on, and Simple
  offers **Reset them**.
* **Based on**: the built-in theme it starts from, which also makes it light
  or dark. Another base of the same kind keeps the colors you changed. A base
  of the other kind turns the theme into that kind: its colors come from the
  new base and only the accent stays (`Ctrl+Z` undoes it). If it was your
  chosen theme, once saved it becomes your theme of its new kind, and the
  built-in theme takes its old place.
* **Contrast**: lists text below 4.5:1, and borders and icons below 3:1, on
  the background, the panel and the selection, each with **Fix**. Fix makes
  the color just light or dark enough and keeps its hue. Translucent colors
  aren't checked.
* **Save** (**Create** for a new theme) writes only the colors that differ
  from the base theme, and closes the editor; `Ctrl+S` saves and keeps it
  open. `Ctrl+Z` and `Ctrl+Y` undo and redo. **Cancel** (or `Esc`) with
  unsaved changes asks once; cancelling again discards them.

```toml
name = "Ocean"
dark = true
base = "midnight"

[colors]
bg = "#071119"
panel = "#10202b"
accent = "#78c8ff"
selected_text = "#a0d8ff"
selection = "#4299cc30"
```

`name` and the boolean `dark` are required. The optional `base` names a built-in
theme with the same light/dark classification; it defaults to Midnight for
dark themes and Daylight for light themes. Every color is optional and
inherits from that base. Use `#RRGGBB` or `#RRGGBBAA` (alpha last). Supported
keys in `[colors]` are `bg`, `panel`, `raised`, `border`, `border_active`,
`disabled`, `text`, `muted`, `faint`, `accent`, `selection`,
`selection_inactive`, `selected_text`, `hover`, `folder`, `folder_edge`,
`file_icon`, `error`, `added`, `removed`, and `changed`. Set
`folder_edge = "none"` to remove that outline.

Invalid properties, colors, or classifications produce an error without
replacing the active appearance. Files are limited to 64 KiB. Custom colors
are not corrected automatically; the theme editor's **Contrast** list points
out the ones hard to read, with a **Fix** for each. The chosen files' names are
saved as `dark_theme_file` and `light_theme_file` in `[app]`. If a chosen file
cannot be loaded at startup, xcmd reports the error and uses the last built-in
choice for that mode without discarding the setting. Choosing a built-in theme
clears the corresponding file setting.

Settings → **About** shows the version (**Copy version info** copies it,
with the system, for a bug report) and **Updates**: whether xcmd is up to
date and when it last checked, with the one action that fits (**Check now**,
**Update**, **Cancel**, **Restart**, **Try again**), the
**Channel** (Release or Prerelease), and **Install updates automatically**,
which installs and restarts xcmd as soon as a download has been verified. It
is off by default and saved as `auto_restart_updates` in `[app]`; downloads
still require your approval. An update also updates every installed plugin
package, into a folder of its new version next to the old one (removed at the
next start). The first update of an installation that had its plugins next to
xcmd installs them as packages instead (with the archive formats) and removes
the copies; changed copies stay as overrides unless you choose **Remove
them**. Links at the bottom go to
the website, the license and the third-party licenses.

When there is something to do about an update, a button in the status bar
says so, and shows the progress in itself: **Update** downloads it,
**Updating 42 %** fills as it downloads (click for **Cancel**), **Verifying…**,
then **Restart** installs it and restarts xcmd now. A downloaded update is also
installed when you close xcmd, so it's never lost: the next start is the new
version. **Update failed** gives
the reason and **Try again**. Right-click it for **Details…** (Settings →
About). If a copy, a search or other work is still running, or the theme
editor is open, Restart asks first; tabs and windows come back after
the restart. Back up, the status bar says **Updated to** and the version for a
few seconds. If the update couldn't be installed, a dialog says why and, if
your previous files were kept aside, where (with **Show**). The palette's **Download update**, **Install update and restart**
and **Automatically install updates (on or off)** do the same. Cancelling a
download deletes what was downloaded so far.

If the saved window position can't be used, because its monitor was
unplugged or the resolution dropped, Windows centers the window on the
primary monitor and shrinks it to fit. On other systems the window manager
keeps the window on screen. Everywhere, the window is never opened larger
than the monitor.

## Accessibility

* **Keyboard:** everything works from the keyboard. The command palette
  lists every command with its shortcut.
* **Screen readers** (via AccessKit: Narrator/NVDA/JAWS on Windows, VoiceOver
  on macOS, Orca on Linux):
  * Each panel is a list box named after its path.
  * Keyboard focus follows the cursor row, so the reader announces the
    item: name, type or size, hidden, modified date, version, and
    "n of m". Column headers say how the list is sorted.
  * Status changes you can't see (folder loaded, errors, toggles, zoom)
    are read out through a polite live region. In the palette, the
    highlighted command is read as you move through the list.
  * Tab strips are tab lists ("tab n of m", selected state). Tabs, close
    buttons, + and the scroll arrows can be activated from the screen
    reader, and switching tabs, however it happens, is announced.
  * The viewer is a read-only document of the lines (or hex rows) on
    screen, named after the file and mode. The reader follows the cursor
    and the selection, and the position from the footer is its
    description. An image is named with its size. Every button says what
    it is and whether it is on (Text / Hex / Image, Wrap, Match case,
    Regular expression), as do the encoding menu's items. The search and
    Go to fields have the focus while you type in them, and their messages
    ("Not found", "On from the start") are read out.
* **Contrast:** the built-in themes meet WCAG 2.2 AA. Text is at least 4.5:1,
  including on the selected row and in the tab strip. The focus outline,
  the active-panel border, the current-tab outline (in both panels) and
  icons are at least 3:1. The light-theme folder gets a thin darker edge
  for this.
  In the viewer, buttons that are on (a mode, Wrap, Match case) are outlined,
  and a scrollbar's thumb is 3:1 even when the mouse isn't on it.
* **Not by color alone:** the cursor row has an outline as well as a fill,
  hidden files are italic as well as dimmed, and errors start with "Error:".
  The viewer's current match is outlined, not only colored.
* **Text size:** `Ctrl++`, `Ctrl+-`, `Ctrl+0` and `Ctrl`+mouse wheel zoom the whole UI (also in
  the palette), in whichever window has the keyboard. Dialogs (Settings, Copy, Rename…) grow
  and shrink with it around their center, within the screen; the main window and the viewer
  keep their size, and their contents adapt. The zoom level is saved in `settings.toml`.
* **Windows contrast themes (High Contrast):** while one is on, xcmd paints
  only with its colors, in place of the chosen theme (Settings › Appearance
  says so). Selections, the cursor and hover show as outlines in the
  highlight and link colors, so text keeps the contrast theme's text color;
  filled buttons and switches use the highlight; tints, syntax colors and
  see-through shades are left out. Turning one on or off, or changing its
  colors, applies at once.
* **More contrast:** Settings › Appearance › **More contrast** shows every
  theme in a more-contrast variant (text 7:1, muted text 6:1, borders 3:1,
  wider focus rings; see Themes and settings). It is also on while macOS's
  **Increase contrast** is (System Settings › Accessibility › Display, read
  again when xcmd gets the focus back), or the Linux desktop portal's
  `contrast` setting (changes apply at once).
* **Reduce motion:** when the system asks for less motion, nothing slides
  or eases: tabs, column headers, Settings rows, switches, scrolling and
  the viewer's scrollbar jump to where they go, spinners hold still, and
  the update button shows a still band. xcmd reads:
  * Windows: **Animation effects** off (Settings › Accessibility › Visual
    effects); changes apply at once.
  * macOS: **Reduce motion** (System Settings › Accessibility › Display);
    read again when xcmd gets the focus back.
  * Linux: the desktop portal's `reduced-motion` setting (GNOME's Reduced
    animation, or whatever the desktop maps to it), or GNOME's older
    Animations switch with portals before 1.21; changes apply at once.

  The cursor's blinking follows its own system setting, as before.

Known gap: the terminal keeps its programs' colors under a Windows
contrast theme and in the more-contrast variant.

## Build and run

Requires Rust 1.100 or newer.

```sh
cargo run --release
```

`xcmd <folder>` starts with that folder in the active panel, and
`xcmd <file>` with the file's folder and the cursor on the file (`xcmd .`:
the current folder). It uses the tab that shows the folder already, or else
the current one, where `Alt+←` goes back to what it showed.

`cargo run` builds the app only. The app embeds the local plugin and launches
it as `xcmd --plugin local` in a separate process. If you build everything
(`cargo build --workspace`), the other plugins are next to `xcmd` too, where it
finds them, and the standalone `xcmd-plugin-local` executable is
there as well, and xcmd uses that instead.

On Linux, eframe needs the usual X11/Wayland development packages. See
[eframe](https://github.com/emilk/egui/tree/master/crates/eframe).

Tests (protocol, listing/cache model, end-to-end plugin test):

```sh
cargo test --workspace
```

### Terminal interface (early milestone)

`cargo run -p xcmd-cli` starts a dual-pane terminal interface using the same
plugin host and listing model as the desktop app. It embeds the local plugin
as a fallback and finds the other file systems as the desktop app does:
next to the executable, in `XCMD_PLUGIN_PATH` and installed. Build the
plugins with the same profile to use them.
Panels display the plugin's visible columns, including file extension, size,
and modification date, with widths adapted to the terminal.

Use the arrow keys to navigate, Enter to open a folder, Backspace to go up,
PageUp/PageDown to move by a page, and Tab to switch panels. Ctrl+PageUp
goes up; Ctrl+PageDown opens the selected folder; Alt+Left/Right navigates
folder history. F9 (or Alt+F1/F2) opens the places menu.
Ctrl+Left/Right opens a folder in the indicated panel, and Ctrl+U swaps
panels. Plugin forms
support Tab, typing, Ctrl+A to clear a field, Enter to submit, Esc to cancel, and PageUp/PageDown to
scroll; Enter or Space opens and closes a section, and Ctrl+Down/Up goes
through a field's suggestions. Ctrl+R refreshes; F10 or Ctrl+Q quits. Some terminals intercept
function-key combinations.

Each panel has its own tabs. Ctrl+T creates a tab at the current folder;
Ctrl+Up opens the selected folder in a new tab. Use Ctrl+Tab / Ctrl+Shift+Tab
to switch tabs, Ctrl+1–8 to select a tab, Ctrl+W to close it, and
Ctrl+Shift+T to reopen the last closed tab. Ctrl+Shift+PageUp/PageDown
reorders tabs. F1 or Ctrl+P opens the searchable command palette; type to
filter commands, then press Enter to run one.
Mouse clicks select tabs and entries, double-clicking opens entries, and
middle-clicking a tab closes it (middle-click a folder to open it in a new
tab). Dragging a tab shows a preview confined to the tab row and a gap at its
drop position, reorders it on release, and scrolls the tab bar when held at an
edge. Creating, switching, closing, reopening, and reordering tabs scrolls the
active tab into view only as needed, preserving the viewport otherwise.
The wheel scrolls the
file list without changing its selection; over an overflowing tab bar it
scrolls tabs left or right. The
`<` and `>` tab-bar controls also scroll one tab at a time.

File operations use the same plugins and transfer engine as the desktop:
F2 renames the current item, F5 copies, F6 moves, F7 creates a folder, and
F8/Delete deletes (using trash when the plugin supports it).
Shift+F8/Shift+Delete permanently deletes. Copy and move default to the other
panel's folder; Shift+F5/Shift+F6 default to the current folder. Destination
folders must be absolute paths in the destination plugin's path space.
Insert toggles an item's selection and advances; Space or right-click toggles
selection without advancing. Ctrl+A selects all items and Ctrl+Shift+A clears
selection. Marked items have a `*`; operations use them instead of the cursor
item, except Rename. Selection clears when navigating.

Alt+Enter shows the properties of the marked items (or the current one) in a
form: what can be changed is a field (permissions as `644`, `rw-r--r--` or
`u+x,go-w`; dates as `YYYY-MM-DD HH:MM`; flags as yes or no), the rest is
listed above. A field left as it is keeps each item's own value. A change
inside folders, or one S3 makes by copying objects onto themselves, is asked
about once more before it is sent.

Each operation has a confirmation dialog; permanent deletion starts with
Cancel focused. Plugin questions and authentication forms appear as dialogs;
Enter overwrites in a name clash and skips in the others. Progress and errors appear in the status row; Esc cancels a
running operation, and quitting is blocked until its result arrives.
Only one operation runs at a time, but browsing remains available.
Copies and moves between plugins merge folders and ask
about existing files. Symbolic links are not followed. Moves remove sources only after
copying and verifying them; remote moves require revision-conditional
removal support. Errors explicitly report partial copies or uncertain
outcomes; cancellation does not roll back completed writes.

This is the first milestone, not yet feature parity with the desktop app:
opening archives, search, viewers (including terminal graphics),
shell integration, and settings are not implemented yet.

To try a plugin that isn't installed, list its package folder (one with a
`plugin.json`) in `XCMD_PLUGIN_PATH`, separated as `PATH` is. The Python
example then shows as a file system of its own, next to Local files:

```sh
XCMD_PLUGIN_PATH=examples/plugins/listdir cargo run
```

A plugin executable named `xcmd-plugin-<id>` next to xcmd is found too, and
replaces the contribution its `hello` names (`package` and `contribution`).

### Continuous integration and releases

[CI](.github/workflows/ci.yml) builds and tests the workspace in parallel jobs on
Windows x64, Linux x64 and macOS (Apple Silicon) for pushes, pull requests and
manual runs. Build and test jobs upload compilation timings as workflow
artifacts, separate from release packages.
After both build and tests succeed on `main`, CI replaces the `prerelease`
GitHub prerelease, versioned by the UTC build time (for example
`20260115-143000`). Run on a tag such as `release/1.0`, it publishes the
release *xcmd 1.0* the same way. A release holds, for each target, the app
(`xcmd-<target>-<version>`, xcmd alone) and one archive per plugin package in
[packages](packages) (`xcmd-plugin-<id>-<target>-<version>`, made by
`xcmd-cli plugin package`, which also checks each executable's `hello`
against the manifest, for pull requests too), plus `plugins-<version>.json`,
the catalog of the packages written by
[scripts/plugin-catalog.py](scripts/plugin-catalog.py). For now it also holds
`xcmd-<version>-<target>`, xcmd with the ten plugins it used to ship next to
it: the updater of xcmd from before packages takes that one, and the next
update moves those plugins to packages. It can go once a tagged release has
carried it.
Each archive includes `LICENSE` and `THIRD-PARTY-LICENSES.txt`, written by
[scripts/third-party-licenses.py](scripts/third-party-licenses.py) from
[cargo-about](https://github.com/EmbarkStudios/cargo-about) output configured by
[about.toml](about.toml). The notices list the crates built for that target
into what the archive holds (the app's add the TextMate grammars and themes
that `irosashi` embeds). Each license text
is printed once, followed by every component's copyright lines; only components
whose text adds terms get a full copy. CI generates them for pull requests too,
so a new dependency whose license isn't in `accepted` (or can't be identified)
fails the build; accept the license or add a `clarify` entry in `about.toml`.

### Plugins

Settings → **Plugins** lists every plugin with its icon, name and version:
Local files, the installed file systems (SFTP, Amazon S3…) and the archive
plugins (asked when the section is first shown). At startup, plugin discovery and the file systems needed by
restored tabs run in the background. Tabs show **Loading…** until their plugin
is ready; a failed plugin shows its error. Each plugin is **Starting…**,
**Ready**, **Not installed** (with the file to put
next to xcmd) or **Failed** (with why); one that can't change anything says
**Read only**. Each one's switch, before its icon, enables or disables it at once
(saved as `disabled_plugins` in `[app]`): a disabled file system isn't started,
leaves the drive menu, and its tabs say so, with **Enable the plugin**; a
disabled archive plugin no longer opens its archives as folders, nor makes
them in Pack. Local files is always on. A failed plugin has **Restart** if it is a file system: it is
started again, its tabs are read again, and the drive menu asks it for its
places when next opened. Tabs of a failed plugin offer **Restart the plugin**
under their error too. A failed archive plugin has **Check again**, and is
tried again anyway with the next archive opened.

Each plugin says where its package was found (built in, installed, next to
xcmd or from `XCMD_PLUGIN_PATH`); a package of several plugins (Archives) is
listed under its name, with its plugins below it. One installed here has
**Remove** (its file systems stop, their tabs say so, and its folder goes;
its settings and saved passwords stay). **Available** lists the packages the
channel's release offers that aren't installed (from its catalog, fetched
with the update check, or when this section is first shown without one).
**Install** downloads one, checks its digest and adds it at once, without a
restart; when the channel's release is another version than this xcmd, it is
**Update to … and install**, which downloads the update with the package (then
**Restart** installs both). A build of your own installs none: build the
plugins with it instead.

**Offers:** when something you do needs a plugin that isn't installed and the
channel's release has one for it, xcmd asks ("Opening backup.7z needs the
Archives plugin") with **Install** and **Cancel** (which declines only this
time), and does it again once the plugin is in: opening an archive as a folder
(Enter, Ctrl+PgDn, from the viewer or from Find Files; found by its name or its
first bytes), Extract (Alt+F9) of archives no plugin here opens, Pack (Alt+F5) when
no plugin here makes archives, a bookmark of a file system not installed, and
a tab of one (restored with the others), which offers **Install the plugin**
under its error and is read once it is in. Find Files with *Search in archives*
counts the archives it skipped because only a plugin not installed opens them
(its footer says so) and offers that plugin at the end, then searches again.
Nothing that runs by itself offers anything.

### SFTP plugin

Install the **SFTP** package (Settings → Plugins), or build it alongside xcmd
(use the same debug/release profile for both):

```powershell
cargo build --release -p xcmd-plugin-sftp
cargo run --release
```

Open **Alt+F1** or **Alt+F2**, and choose the **SFTP** node's
name to manage connections, or a saved connection in it to connect
directly. To add one, choose **New connection…** at the end of the SFTP
node: a form asks for its name, hostname, port (22 by default), username
and, optionally, a private key file, and the new connection opens once it
is saved. The plugin's root
lists saved connections as directories; there **F7** shows the same form,
and puts the cursor on the new connection once it is saved.
The connections are in your own order, there and in the drive menu:
`Alt+↑` / `Alt+↓` move the one at the cursor (sorted by a column, the list
goes back to your order so you see the move), and a third click on the
Name header goes back to it, as in Bookmarks. Enter a saved connection to browse the
server's root; paths are `/connection-name/remote/path`. **F2** renames a
connection (or use **F6** within `/` to change its name), and **F8** removes
the bookmark, not the server's files. Connection bookmarks cannot be copied
or moved into a remote directory.
**Alt+Enter** on saved connections opens their settings on a **Connection**
tab: hostname, port, username, private key file, whether to use the SSH
agent, and the SSH tunnel, for one connection or several at once (**Ctrl+Z**
undoes the change). A new hostname, port or tunnel is another server, so its
key is verified again on the next connection. When the account (username,
hostname, port, tunnel) changes, its saved password is forgotten unless
another connection uses it.
To load it from somewhere else, put its package folder in
`XCMD_PLUGIN_PATH`.

On first connection, the plugin asks you to verify the server's SHA-256 SSH
host-key fingerprint. Verify it independently before trusting it. The key is
pinned in the connection configuration; a changed key is rejected before
credentials are sent.

The plugin logs in as `ssh` does: with your SSH agent's keys and your key
files first, then with a password if the server still wants one. If
`ssh user@host` works for you without a password, the connection usually
does too, with no setup:

* **The SSH agent.** On Linux, BSD and macOS, the agent named by
  `SSH_AUTH_SOCK` (OpenSSH's agent, gpg-agent, GNOME Keyring, 1Password,
  KeePassXC, Secretive, macOS's own). On Windows, `SSH_AUTH_SOCK` if it
  names a pipe, then the OpenSSH Authentication Agent service
  (`\\.\pipe\openssh-ssh-agent`, also used by 1Password and Bitwarden),
  then Pageant (PuTTY, KeeAgent, gpg4win). At most 5 of the agent's keys
  are offered. The private keys stay in the agent, and the agent is never
  forwarded to the server. An agent that isn't running is skipped quietly.
* **Key files.** `~/.ssh/id_ed25519`, `id_ecdsa` and `id_rsa`, those that
  exist, in that order. OpenSSH, PEM/PKCS#8 and PuTTY `.ppk` (versions 2
  and 3) files are read; Ed25519, ECDSA and RSA keys work. RSA keys sign
  with SHA-2 only. On Linux, BSD and macOS, a key file that others can
  read is skipped, as `ssh` does (`chmod 600` it).
* **A key with a passphrase** asks for it in an **Unlock SSH key** form.
  **Unlock** keeps the key unlocked until xcmd exits; **Unlock and save**
  also saves the passphrase in the OS credential store (service
  `xcmd.sftp.key`, named by the key's SHA-256 fingerprint), so one saved
  passphrase serves every connection that uses the key. A saved passphrase
  is kept when connections are removed; delete it in Credential Manager,
  Keychain or your Secret Service if you no longer want it. A key the agent
  holds is never asked about.
* **A key of its own.** Set **Private key file** when creating the
  connection, or `identity_file` in its configuration (`~` is your home
  folder; a relative path is in `~/.ssh`). Then only that key is offered,
  from the agent if it holds it, otherwise from the file, like OpenSSH's
  `IdentitiesOnly`. That keeps a full agent from using up the server's
  allowed attempts. `agent = false` never asks the agent for that
  connection, for example when your agent asks you to confirm every use.
* Servers that want two methods (a key and then a password or a one-time
  code) are supported. When nothing works, the error lists what was tried
  and what the server accepts.

The connections list shows what each one logs in with in its **Login**
column: `Agent and keys`, `Keys` (with `agent = false`), or the name of its
key file.

Passwords are requested only if the server requires
password authentication, and saved after successful authentication in
Windows Credential Manager, macOS Keychain, or the desktop Secret Service
on Linux/BSD. If saving fails after authentication succeeds, the plugin
offers **Continue without saving** or **Cancel**. Continuing keeps the
authenticated connection usable, but you may need to enter the password
again when reconnecting. The error is reported, never silently ignored or
replaced with plaintext storage. Keyboard-interactive authentication also supports
server-provided forms (including OTP challenges); only an unambiguous
password challenge is persisted.

Connection details are owned by the plugin:

```toml
[plugin.sftp]
columns = "name ext size modified"

[plugin.sftp.connections."My server"]
host = "sftp.example.com"
port = 22
username = "alice"
# host_key is added after you approve the server's fingerprint.
# Optional: log in with this key only, and/or never ask the agent.
identity_file = "~/.ssh/id_ed25519_work"
agent = false
```

If your agent is somewhere else, say where (a Unix socket, a Windows pipe,
or `pageant`):

```toml
[plugin.sftp]
agent_path = '\\.\pipe\my-agent'
```

No passwords or passphrases are written to TOML. Renaming a connection keeps its password;
removing the last bookmark for an account removes its saved password.
The app only displays generic plugin forms and has no SFTP-specific
configuration or authentication UI. These forms use the same styling as
copy/move/delete dialogs, with masked password fields and required-field
validation. **Enter** submits from an input field; **Escape** cancels.
Questions without input fields initially focus **Cancel**, so trusting a
server requires an explicit choice.

The native Windows credential-store integration test is opt-in:
`cargo test -p xcmd-plugin-sftp native_password -- --ignored`. It requires
working Credential Manager access. Regular SFTP tests use a loopback SSH
server and an isolated test credential store without touching saved passwords.
For native shell-protocol coverage, build the SFTP executable and set
`XCMD_TEST_NATIVE_SFTP` to its absolute path before running the SFTP tests.
This uses the same loopback fixture with credential-free test authentication.

The plugin supports browsing, the internal viewer, folder creation, rename,
permanent recursive deletion, and copies/moves within one connection.
Copies to/from local files and other plugins use staged transfers. Uploads
use a temporary remote file followed by a non-overwriting SFTP rename.
Copies and moves within one connection merge folders and ask about existing
files as local ones do; a move renames what isn't there yet on the server.
Failed directory operations may
leave completed items. Cross-connection copies within SFTP currently need
an intermediate local folder.

Files edited with `F4`, and files that Extract overwrites, are replaced only
if they are still as they were read. The new file is uploaded next to the old
one, gets its permissions (and its owner and group where the server allows
it), and takes its place in one step on servers with OpenSSH's `posix-rename`;
on others the old file is moved aside first, and put back if that fails. A
symbolic link stays, and the file it leads to is replaced. SFTP can't check
and replace in one step: with `posix-rename`, a change that someone else makes
in the moment between the two is lost.

SFTP v3 has no conditional delete either: a move to another plugin removes
each original only if it is still as it was copied, checked right before.
Range reads check file size and modification
time before and after reading; SFTP's seconds-resolution metadata cannot
detect a same-size rewrite that preserves that timestamp. Terminal support
for remote plugins remains disabled.

#### SSH tunnels

A server that can only be reached from another one (a bastion, or jump host)
is connected to through it, as `ssh -J` does: open **SSH tunnel** in the new
connection's form and enter that SSH server. The connection's own hostname is
then as the SSH server knows it: `localhost` is the SSH server itself.

An SSH server is entered once. The `▾` of the tunnel's **Host** lists those
used before, the servers of your SFTP connections and the hosts named in your
`~/.ssh/config`; picking one fills in the
rest. Its key and password are the same ones an SFTP connection to it uses, so
they aren't asked about twice. It has to allow TCP forwarding; it needn't offer
SFTP or a shell.

From `~/.ssh/config` (and what it includes), `HostName`, `User`, `Port`,
`IdentityFile` and a single `ProxyJump` are filled in; a new SFTP connection's
**Hostname** suggests those hosts too, with the tunnel for one behind a
`ProxyJump`. They are copied into the connection: a later change to the file
doesn't change it. Hosts reached by a `ProxyCommand` or several jumps aren't
suggested, and `Match` blocks other than `Match all` are ignored.

FTP, WebDAV, SMB, SQL Server and MariaDB / MySQL connections have the same
section.

The SSH servers are saved for all plugins, by `user@host` (and `:port`, unless
it is 22):

```toml
[ssh."alice@bastion.example.com"]
# host_key is added after you approve the server's fingerprint.
# Optional, as for a connection:
identity_file = "~/.ssh/id_ed25519_work"
agent = false

[plugin.sftp.connections."Inner server"]
host = "inner.example.com"
port = 22
username = "alice"
ssh = "alice@bastion.example.com"
```

A change to an SSH server is for every connection through it. It is forgotten
when the last of them is removed, and its password too, unless an SFTP
connection uses the same account.

### FTP plugin

Install the **FTP** package (Settings → Plugins), or build it next to xcmd
with `cargo build -p xcmd-plugin-ftp`. Its node in the drive menu
(**Alt+F1** / **Alt+F2**) lists the saved connections; **New
connection…** (or **F7** at its top level) asks for a name, the hostname,
the port (21) and a username (empty: anonymous). The hostname may be an
address: `ftps://host` is TLS from the start (port 990), `ftp://host:2121`
names a port. Connections are in your own order (`Alt+↑` / `Alt+↓`),
renamed with **F2** and removed with **F8**, and **Alt+Enter** edits their
settings on a **Connection** tab, as for SFTP. A connection opens in the
folder the server starts you in; paths are `/connection-name/remote/path`.

Connections are encrypted: the plugin asks for TLS (`AUTH TLS`, FTPES) and
encrypts the data connections too (`PROT P`). If the server offers no TLS,
you are asked before connecting without it, and the connection then stays
unencrypted (**Encryption** on its Connection tab changes that). A
certificate that no authority this computer trusts vouches for (a
self-signed one) is shown with its SHA-256 fingerprint; trusted, it is
pinned in the connection's settings and accepted until it changes. A
password is asked for when the server wants one; **Save and connect** keeps
it in the OS credential store (in portable xcmd, under the master
password).

Files can be viewed, edited (saved back only if the file didn't change on
the server meanwhile), copied, moved, renamed and deleted, folders made and
added up (**Space**, **Alt+Shift+Enter**). An upload goes to a hidden
`.name.xcmd-part` first and is renamed into place when complete, so a
stopped copy leaves the old file as it was. Modification times are kept
where the server can set them (`MFMT`). Folders are listed with `MLSD`
where the server has it, else `LIST` as Unix and Windows (IIS) servers
write it; links to folders can be entered. Data connections are passive
(`EPSV`, then `PASV`, with the control connection's address); where the
server's passive ports can't be reached (a firewall in front of it), the
plugin switches to active mode (`EPRT`, then `PORT`) for that server.
Names are UTF-8, or Latin-1 on a server that doesn't announce UTF-8 and
sends names that aren't. A download that breaks off resumes where it
stopped (`REST`); an upload whose connection drops is tried once more.

A server that only an SSH server can reach is reached through **SSH tunnel**
in the form, as for [SFTP](#ssh-tunnels). Data connections go through it too;
they are then always passive, so the SSH server has to be allowed to reach the
FTP server's passive ports.

### WebDAV plugin

Install the **WebDAV** package (Settings → Plugins), or build it with
`cargo build -p xcmd-plugin-webdav`. **New connection…** in its node of the
drive menu (or **F7** at its top level) asks for a name, the URL of the
folder to show and a username (empty: no sign-in). For Nextcloud and
ownCloud the URL is `https://host/remote.php/dav/files/USERNAME/`, with an
app password (Settings → Security on the server); a NAS or Apache's
`mod_dav` names its own. Saved connections are ordered, renamed, removed
and edited (**Alt+Enter**) as for FTP and SFTP; paths are
`/connection-name/folder/file`.

`https://` is verified like FTPS: a certificate no trusted authority
vouches for is shown with its fingerprint and pinned once you trust it.
Before using an `http://` URL you are asked, since the password and files
then cross the network unencrypted. Sign-in is Basic or Digest, as the
server asks; a password is asked for when it wants one, and **Save and
connect** keeps it in the OS credential store.

Files are viewed and copied in ranges (a listing or read whose connection
drops is asked again once), and written back only while they are as they
were read (the server compares their ETag, `If-Match`; a new
file is made only where there is none, `If-None-Match`). Copies and moves
within a connection happen on the server (`COPY`, `MOVE`), and folders are
deleted in one request. Modification times are kept where the server takes
them: Nextcloud and ownCloud do (`X-OC-Mtime`, `lastmodified`); elsewhere
an upload has the time it was made.

A server that only an SSH server can reach is reached through **SSH tunnel**
in the form, as for [SFTP](#ssh-tunnels). The URL stays the server's own, and
its certificate is checked for that name.

### SMB plugin

Install the **SMB** package (Settings → Plugins), or build it with
`cargo build -p xcmd-plugin-smb`. It reaches Windows file sharing (SMB 2
and 3: Windows, macOS, Samba, NAS boxes) on Linux and macOS, where a share
isn't a path of the system; on Windows, `\\server\share` paths work in the
local panels too. **New connection…** (or **F7** at its top level) asks
for a name, the server (`nas`, `10.0.0.5`, `\\nas`), the port (445) and a
username: `DOMAIN\name` for a domain account, empty to sign in as a guest.
A connection lists the server's shares (not the administrative ones, such
as `C$`; type `/connection/C$` to open one); paths are
`/connection/share/folder/file`. Connections are ordered, renamed, removed
and edited (**Alt+Enter**) as for the other servers, and a password is
asked for when the server wants one and saved on request.

Signing and encryption are negotiated as the server asks (SMB 3.1.1
encrypts where the share requires it). Files are read in ranges and
written back only while their size and time are as they were read. An
upload goes to a hidden `.name.xcmd-part` and is renamed into place, and
keeps its modification time. Copies of files within a share happen on the
server where it can (server-side copy), else through this computer.
Folders' times are not set. A dropped connection reconnects by itself.

A DFS link to another server is followed only once you allow it: opening it
asks whether to sign in there with the same password, and the connection
remembers it (**Other servers** on its Connection tab). Junctions and symbolic
links are shown as links; deleting one, or a folder it is in, leaves what it
leads to alone. Samba before 4.23 doesn't tell what is a link: there, deleting
a folder with a symbolic link to another folder in it deletes that one's files
too.

A server that only an SSH server can reach is reached through **SSH tunnel**
in the form, as for [SFTP](#ssh-tunnels), also on Windows. DFS links to other
servers aren't followed then, as they would bypass the tunnel. The server sees
itself addressed as `127.0.0.1`: one set to check the name clients use
(`SmbServerNameHardeningLevel`) refuses that.

### Android plugin

Install the **Android** package (Settings → Plugins), or build it with
`cargo build -p xcmd-plugin-adb`. It needs Android's platform tools
(`adb`) on this computer: on `PATH`, in `ANDROID_HOME`'s SDK, or where
Android Studio puts them; the plugin starts the adb server if it isn't
running (`ADB_SERVER_SOCKET` names another one). Turn on **USB
debugging** on the phone (Settings → Developer options), connect it, and
allow this computer when the phone asks; `adb connect host:port` adds one
over Wi-Fi.

Its node in the drive menu lists the connected devices, by serial, with
their model and state (**Not allowed yet** until the phone accepts this
computer). A device opens in `/sdcard`, the phone's shared storage;
`/sdcard/DCIM` holds the camera's photos. Paths are
`/serial/folder/file`, and Backspace goes up to the device's `/`.

Files are listed, read and written through adb's file transfer, with
64-bit sizes on Android 11 and later; a read of the next part of a file
continues the same transfer. Uploads go to a hidden `.name.xcmd-part`,
keep their modification time and are moved into place only if the file
is as it was read. Folders are made, copied (on the phone, `cp -rp`),
moved, renamed and deleted with the phone's own shell, and times set with
`touch`. What the phone doesn't let the shell user read (other apps'
data, most of `/data`) shows as access denied.

The terminal (**Ctrl+`**) at a device's places is the phone's own shell
(`adb shell`), in the panel's folder, one per device. The panel follows
its `cd`, and a `cd` is typed in it when the panel moves. On Android 7 and
later the window's size follows the terminal's; following the folder
needs `base64` on the phone (Android 8 and later).

### Cloud drives: OneDrive, Dropbox, Google Drive

Install the **OneDrive**, **Dropbox** or **Google Drive** package
(Settings → Plugins), or build them with `cargo build -p
xcmd-plugin-cloud`. **New connection…** in a node of the drive menu asks
only for a name; when the connection first opens, your browser opens the
service's sign-in page. Sign in, allow Cross Commander, then choose
**Continue** in xcmd for Dropbox, after pasting the code its page shows.
OneDrive and Google Drive finish automatically when the browser returns. The
lasting sign-in (a refresh token) goes to the OS credential store, so the
next time connects at once; several connections can sign in to several
accounts. Paths are `/connection/folder/file`.

Each service needs an app registration, the "client ID" a sign-in names.
A build carries one when it is built with `XCMD_ONEDRIVE_CLIENT_ID`,
`XCMD_DROPBOX_CLIENT_ID` or `XCMD_GDRIVE_CLIENT_ID` and
`XCMD_GDRIVE_CLIENT_SECRET` set (CI takes them from the repository's
variables). Otherwise, or to use your own, put it in a connection's
settings (**Alt+Enter**, App) or for all connections in `settings.toml`:

```toml
[plugin.onedrive]   # entra.microsoft.com → App registrations: personal and work
client_id = "…"     # accounts, Mobile and desktop redirect http://localhost,
                    # permissions Files.ReadWrite and offline_access
[plugin.dropbox]    # dropbox.com/developers/apps: Scoped access, Full Dropbox,
client_id = "…"     # files.metadata.read, files.content.read and .write
[plugin.gdrive]     # console.cloud.google.com: enable the Drive API; an OAuth
client_id = "…"     # client ID for a Desktop app
client_secret = "…"
```

For your own Google app, xcmd asks for the client secret when a connection
needs it and saves it in plaintext in that connection's settings. A secret
configured under `[plugin.gdrive]` is used with its client ID (or any
client ID if no plugin-wide ID is set). Changing a connection's client ID
discards its saved secret.
To replace a connection's saved secret, remove its `client_secret` and
`client_secret_id` from that connection in `settings.toml`; xcmd asks again.

Files are read in ranges and written back only while they are as they
were read: OneDrive compares eTags (`If-Match`), Dropbox uploads in
`update` mode at the revision read and downloads exactly that revision;
Google Drive has no conditional writes, so its version is compared just
before. Big files upload in parts. Copies and moves within a connection
happen in the cloud; deleting moves items to the service's recycle bin or
trash (Dropbox: its deleted files). Modification times are kept (Dropbox
only as a file is uploaded). Google Drive allows two files of one name in a
folder: the second shows as `name (2)`. Google Docs, Sheets and Slides are
listed, but have no bytes to copy: open them at drive.google.com.

### SQL Server plugin (in development)

Install the **SQL Server** package (Settings → Plugins), or build
`xcmd-plugin-mssql` next to xcmd, to browse Microsoft SQL Server and
Azure SQL (SQL Server 2017 or later). It talks to the server directly: no
ODBC driver, sqlcmd or SSMS is needed.

```powershell
cargo build --release -p xcmd-plugin-mssql
cargo run --release
```

Open **Alt+F1** or **Alt+F2** and choose **New connection…** in the **SQL
Server** node (or **F7** in its list): a form asks for a name, the server
(`host`, `host\instance` or `host,port`, as in SSMS), a user and,
optionally, the database to open first. The user decides how you sign in:

* empty: Windows sign-in as yourself (on Windows; on Linux and macOS
  through Kerberos, after `kinit`, in release builds);
* `DOMAIN\name`: Windows sign-in with that account and its password
  (Windows only);
* anything else: a SQL Server login and its password.

A password is asked for when connecting; **Connect and save password**
keeps it in the OS credential store, never in a file. If the server's
certificate isn't trusted (often a server's own, self-signed one), you are
asked once whether to trust that server; the answer is kept with the
connection. The connection is always encrypted (`encryption = "strict"`
in its settings for TDS 8, `"optional"` to allow servers that can't).

On Windows a server on this computer (`.`, `(local)`, `localhost` or the
computer's name, without a port) is reached by its local named pipe first,
then by TCP: a new SQL Server Express, which accepts neither TCP/IP nor
remote named pipes, works as installed (as SSMS reaches it by shared
memory, which isn't documented for other clients). `np:` forces a named
pipe (`np:.\SQLEXPRESS`, `np:\\server\pipe\sql\query`), `tcp:` forces
TCP. Elsewhere, and for other servers, it is TCP: SQL Server Express
accepts TCP/IP connections once that is turned on in SQL Server
Configuration Manager.

A server behind a bastion is reached through **SSH tunnel** in the form, as
for [SFTP](#ssh-tunnels): the server is then as the SSH server knows it, always
by TCP, and a named instance needs its port (`host\instance,port`).

The tree, with columns of its own at each level:

```
/prod                                  databases: Size, State, Recovery, Level, Created
/prod/Sales                            Tables, Views, Procedures, Functions, Synonyms, Types, Schemas, Users
/prod/Sales/Tables                     dbo.Customers …: Rows, Size, Created, Modified
/prod/Sales/Tables/dbo.Customers       Columns, Keys, Indexes, Constraints, Triggers, Create.sql
/prod/Sales/Tables/dbo.Customers/Columns   Id, Name …: #, Type, Null, Default, Identity / computed
/prod/Sales/Procedures                 dbo.usp_Refresh.sql …: Type, Created, Modified
```

Objects are named `schema.name` (in brackets only when needed:
`[my.schema].[odd]]name]`); a `/` in a name shows as `∕`. System objects
are hidden items. **F3** shows a `.sql` file: a procedure's, function's,
view's or trigger's definition, a table's `CREATE TABLE` script built from
the catalog, or a synonym's, type's, schema's or user's. Row counts and
sizes come from the catalog (no `COUNT(*)`). Saved connections are
reordered with `Alt+↑` / `Alt+↓`, renamed with **F2** and removed with
**F8** (which forgets the password too, unless another connection uses
it). **Alt+Enter** shows and changes their settings on a **Connection** tab,
of one or several at once (**Ctrl+Z** undoes the change): the server, user and
database, encryption, whether to trust the server's certificate, the SSH
tunnel, read only, and how the grid reads rows. Another server or tunnel
means its certificate is asked about again. Nothing in the server can be changed from the panels yet (the console
runs anything).

**F3 on a table or view** opens its rows in a grid window (with its name
and folder in the header, as the viewer's), and **Shift+F3** shows them in
the quick view beside the list, following the cursor from table to table
(**F3** there opens the same grid in a window; **Tab** goes back to the
list; **Shift+F3** or **Esc** closes it). Either opens at once
whatever its size: the plugin keeps one query open and reads only as far
as the grid needs (and 10,000 rows ahead), on a connection of its own.
Click a column's header to sort by it on the server (again: descending,
then not sorted), **Shift**+click to add a column; drag a header's edge
to resize it, or the header to move its column. Right-click a header to
hide or show columns, or put them back as the table has them (**Reset
columns**). That layout is kept for the table while xcmd runs, not saved. **Ctrl+End** reads every row and goes to the last (**Esc**
stops). **Shift** with the arrow keys selects; **Ctrl+C** copies the
selection as tab-separated text, **Ctrl+Shift+C** with the column names.
**Ctrl+F** (or **F7**, or the magnifier) finds text in the rows, from the
cursor on (**Enter** the next, **Shift+Enter** the one before), reading on
as far as it has to (**Esc** stops). **Ctrl+S** (or ⤓) exports the rows to
CSV, all of them in the grid's order and the columns as shown, into the
other panel's folder when it is a local one: values cut short in the grid
are read whole. The defaults are what Excel here expects: UTF-8 with a BOM,
and where numbers are written with a decimal comma (Slovak, German…) `;`
between fields and decimal commas in numbers; the choices are remembered
while xcmd runs. The same works in the viewer's Table mode for CSV files.
Long values (`nvarchar(max)`, `xml`, binary) are cut short in the grid.
**Shift+F3** (or **Enter**, or a double-click) shows the cursor's cell
whole in the standard viewer below the rows, following the cursor: text
with search and highlighting, hex, or a picture if it is one; **F3**
opens it in a viewer window. Values cut short are read whole by the row's
primary key (or another unique index). **Tab** goes between the rows and
the cell's viewer, and its top edge can be dragged. Reading takes no shared locks where the database allows it:
with read-committed snapshot on it reads as usual, else with snapshot
isolation if allowed, else uncommitted data (the footer then says *Dirty
read*). Set `grid_isolation = "read_committed"` on a connection to read
committed data with locks instead. A query asked nothing for 10 minutes
(2 with `read_committed`) is closed and run again when more rows are
needed.

**The console.** The terminal (**Ctrl+`**) at a connection's places is a
SQL console on a connection of its own, so temp tables, `SET` options and
transactions last until it closes. Its prompt is `prod/Sales>`
(`prod/Sales*>` in yellow while a transaction is open). A batch runs on a
line holding only `GO` (`GO 3` runs it three times), on Enter after a
trailing `;`, and always on **F5** or **Ctrl+E**, as in SSMS. A `;` inside
`BEGIN … END` or in a `CREATE` or `ALTER` of a procedure, function,
trigger or view doesn't run it (the continuation prompt shows `GO>`
then); neither do `GO` and `;` in strings, comments or `[names]`.
**Shift+Enter** starts a new line, **↑**/**↓** go through the lines and
then the history (kept in `mssql-history.txt` next to the settings), and a
paste is inserted, not run line by line. A query typed in xcmd's command
line runs, `;` or not. Results are tables that fit the terminal (numbers
right-aligned, `NULL` dimmed, at most `console_rows` rows, 500 by
default), with `PRINT` messages, row counts, errors with their line, and
the time taken. **Ctrl+C** cancels a running batch on the server. The
console follows the panel's database (`USE`), and the panel follows the
console's when you type `USE`. A few commands: `:r file.sql` runs a script
(from your home folder, or a full path), stopping at its first error
unless `:on error ignore`; `:out file.csv` writes the next result to a
CSV file (as Export to CSV writes them); `\x` shows rows one by one; `:help`; `exit`
closes it (warning first if a transaction is open).

Connections are saved in the settings file:

```toml
[plugin.mssql.connections.prod]
server = "db.example.com,1433"
user = "reporting"
database = "Sales"            # opened first (optional)
encryption = "mandatory"      # or "strict", "optional"
trust_server_certificate = false
read_only = true              # browsing only (the default)
ssh = "alice@bastion.example.com"  # through this SSH server (optional)

[plugin.mssql]
console_rows = 500            # rows of a console result shown at most
```

To load it from somewhere else, put its package folder in
`XCMD_PLUGIN_PATH`. Release builds for Linux and macOS have the `kerberos`
feature on; building it needs the Kerberos headers (`libkrb5-dev`) and
libclang.

### MariaDB / MySQL plugin (in development)

Install the **MariaDB / MySQL** package (Settings → Plugins), or build
`xcmd-plugin-mysql` next to xcmd, to browse MariaDB (10.3 or later)
and MySQL (5.7 or later) the way the SQL Server plugin browses SQL Server:
the same tree of folders with columns of their own, the grid for tables'
rows and a SQL console. It talks to the server directly: no client library
is needed.

```powershell
cargo build --release -p xcmd-plugin-mysql
```

**New connection…** in the **MariaDB / MySQL** node asks for a name, the
server (`host`, `host:port`, `[IPv6]:port`, or on Linux and macOS a Unix
socket's path such as `/run/mysqld/mysqld.sock`), the user and,
optionally, the database to open first. A password is asked for when
connecting (leave it empty for accounts that sign in by socket);
**Connect and save password** keeps it in the OS credential store. The
connection is encrypted when the server can be (`tls = "required"` to
insist, `"disabled"` never); if its certificate isn't trusted (MySQL and
MariaDB make their own, self-signed ones), you are asked once whether to
trust that server. MariaDB's ed25519 sign-in works too.

A server that only an SSH server can reach, or that only listens on its own
`localhost`, is reached through **SSH tunnel** in the form, as for
[SFTP](#ssh-tunnels): the server is then as the SSH server knows it. The client
library only connects to addresses, so xcmd opens a port on `127.0.0.1` for
each connection, which takes that one connection only.

**Alt+Enter** on saved connections shows and changes their settings, the
tunnel included, as for SQL Server.

```
/prod                                databases: Size, Character set, Collation
/prod/shop                           Tables, Views, Procedures, Functions, Events, Users
/prod/shop/Tables                    customers …: Rows, Size, Engine, Created, Modified, Comment
/prod/shop/Tables/customers          Columns, Keys, Constraints, Triggers, Indexes, Create.sql
/prod/shop/Tables/customers/Columns  id, name …: #, Type, Null, Default, Extra
/prod/shop/Procedures                refresh_totals.sql …: Definer, Created, Modified
/prod/shop/Users                     ann@%.sql …: Privileges in, Privileges
```

A database is MySQL's schema, so objects are named by their names alone.
The system databases (`mysql`, `sys`, `information_schema`,
`performance_schema`) are hidden items. A database's size is added up only
for the databases on screen, since that can take a while on big servers.
Row counts and sizes are the server's estimates. **F3** on a `.sql` file
shows what `SHOW CREATE` says, ready to run again (procedures, functions,
triggers and events between `DELIMITER` lines, as `mysqldump` writes
them). **Users** lists the accounts with privileges in the database, on
some of its tables, or on every database (as far as you may see them);
an account's `.sql` is its `CREATE USER` and its `GRANT`s.

**F3 on a table or view** opens its rows in the grid, as for SQL Server:
one query, read only as far as the grid needs, sorted on the server by any
column. InnoDB reads from a snapshot and blocks no one; for other engines
(MyISAM, Aria) writes wait while the rows are open, which the footer says,
and the query is closed after a minute without reading (otherwise after 5
minutes: an open query also holds the table's metadata lock, which an
`ALTER TABLE` waits for). Values cut short are read whole by the primary
key, or a unique index without NULLs.

**The console** splits statements as the `mysql` client does: at `;` (or
the delimiter `DELIMITER` sets), at `\G` (rows shown one at a time) and
`\g`, and always on **F5** or **Ctrl+E**. A procedure's, function's,
trigger's or event's `BEGIN … END` runs at its `END;` without changing the
delimiter. The prompt is `prod/shop>` (`prod/shop*>` while a transaction
is open; `->`, `'>` or `` `> `` while a statement isn't finished). Results
show as `mysql` shows them (`3 rows in set`, `Query OK, 1 row affected`,
warnings, `ERROR 1054 (42S22): …`), binary values in hex. **Ctrl+C** stops
a running statement (`KILL QUERY`). `source file.sql` (or `\. file.sql`,
`:r`) runs a script, `:out file.csv` writes the next result to a CSV
file, `\x` shows every result a row at a time, `exit`,
`quit` or `\q` closes it. The history is kept in `mysql-history.txt`.

```toml
[plugin.mysql.connections.prod]
server = "db.example.com:3306"
user = "reporting"
database = "shop"             # opened first (optional)
tls = "preferred"             # or "required", "disabled"
trust_server_certificate = false
read_only = true              # browsing only (the default)
ssh = "alice@bastion.example.com"  # through this SSH server (optional)

[plugin.mysql]
console_rows = 500            # rows of a console result shown at most
```

### S3 plugin

Install the **Amazon S3** package (Settings → Plugins), or build
`xcmd-plugin-s3` next to xcmd, to browse Amazon S3 or an S3-compatible
service alongside local files. Each selected AWS profile uses its own
credentials and region configuration. The SDK discovers each AWS bucket's
region. On Windows, for example:

```powershell
cargo build --release -p xcmd-plugin-s3
cargo run --release
```

For debug builds, omit `--release` from both commands; mixing debug and release builds puts the
executables in different directories.

Open **Alt+F1** or **Alt+F2** and choose an entry under **AWS S3**;
its buckets appear in the panel. Profiles come from the standard AWS config
and credentials files, including `AWS_CONFIG_FILE` and
`AWS_SHARED_CREDENTIALS_FILE` overrides. Set `AWS_REGION` if a region is not
configured. A profile can use an environment credential source if configured
to do so. Restart xcmd after building the plugin yourself.

For a compatible service set `XCMD_S3_ENDPOINT` to its endpoint URL; standard
`AWS_ENDPOINT_URL_S3` and `AWS_ENDPOINT_URL` are also supported. Custom
endpoints use path-style requests. Configure that service's credentials and
region separately. The plugin needs permission to list buckets and list/read
objects, plus the corresponding S3 write, tagging, and multipart permissions
for mutations.

The virtual root `/` lists profiles; `/@profile` lists that profile's buckets,
and `/@profile/bucket/prefix` lists objects and prefixes. Profile names in paths
are URL-encoded. Tabs remember which plugin they use. The internal viewer can show
S3 objects, and `Enter` and `F4` open and edit them in temporary copies (see
[Editing files](#editing-files)). `F5` and `F6` copy and move between S3 and
other plugins (see
[Creating folders, renaming and deleting](#creating-folders-renaming-and-deleting)).

Folders are S3 prefixes; `mkdir` creates a trailing-slash marker. Rename and
move copy objects and then delete the source; they are not atomic. A cancelled
or failed operation can leave partial copies or a partially moved/deleted
folder. S3 versioning retains earlier versions when current objects are
deleted. Copies and moves between profiles download through xcmd and upload
using the destination profile; large objects use multipart uploads. Bucket
creation/deletion and trash are not offered.
For safety, a cross-profile transfer to the same bucket and object key is
refused because the two profiles may refer to the same object.

The plugin uses conditional writes and deletes to protect against concurrent
changes. An S3-compatible service **must honor** the relevant conditional
read, copy, multipart completion, put, and delete headers; services that ignore
them cannot safely protect existing data. ETags do not detect every
metadata-only change. Keys with empty, `.` or `..` path components or control
characters cannot be represented, nor can a file and folder with the same
name; the plugin reports an error instead of silently omitting them.

### ZIP archives (in development)

Press `Ctrl+PgDn` on a ZIP-compatible file to browse it, including archives inside other
ZIP files, from local files or a plugin supporting `read`. Use `..` to return
to the containing folder. The ZIP provider comes in the **Archives** package
(Settings → Plugins), with those for the other archive formats and disk images,
and runs in a separate process; an `xcmd-plugin-zip` you build next to xcmd is
used instead.
The ZIP provider advertises extensions including ZIP, JAR, WAR, EAR, APK,
AAB, CBZ and XPI, and ZIP byte signatures, so archives with other names can
also be recognized. Plugins named `xcmd-plugin-<id>` next to the app can
advertise container rules; content signatures take precedence over
extensions, and ambiguous matches are reported instead of chosen silently.
While an archive is opening, the panel shows an indicator; press `Esc` or use
the background tasks menu to cancel. Moving the cursor to another item also
cancels the pending open.
Local archives are read in place: ZIP, TAR, 7z and RAR providers read only
their index (the ZIP central directory, or the TAR, 7z and RAR headers) and
then the requested entries, so opening does not copy the archive. If the file
changes on disk while it is open, further reads fail and it has to be opened
again. GZ, XZ, BZ2 and ZST streams have no index of their contents, so opening one
(including a `.tar.gz`, `.tar.xz`, `.tar.bz2` or `.tar.zst`) decompresses it into a temporary file.
For plugin sources such as S3, browsing
reads revision-pinned ranges for the archive index and requested entries rather
than downloading the entire archive. Reads use up to 256 KiB blocks and opening
an archive reads its complete central directory, so small archives may be
downloaded entirely and large directories still require multiple requests.
Reading an entry decompresses and verifies the whole entry into a temporary
file, including when it is a nested ZIP. This requires temporary disk space
and may take time for large entries. Editing
materializes the pinned archive in the background before writing it back.
Files can be copied out with `F5`. Local archives and archives whose outermost
source is a plugin supporting conditional writes can also be edited: create folders,
rename, delete, copy or move entries within the mounted archive, and copy files
and folders into it from another plugin. `F4` edits an entry in a temporary
copy, which saving writes back into the archive (see
[Editing files](#editing-files)). Moves into an archive are supported
from local files, writable ZIPs and plugins supporting conditional source
removal. Existing destinations are not replaced. Nested
archives are rewritten outward, and changes are rejected if the source has
changed. Each container provider prepares its own replacement over the plugin
protocol; xcmd commits the bytes through the outer parent plugin. Local edits
temporarily stage the original alongside the archive
before installing the replacement, then remove it on success. There is a brief
interval when the original path is absent; an error reports any staged original
that needs recovery. An interruption may leave an `.xcmd-stage-*` file or folder.
Local filesystem metadata other than basic permissions may not be preserved. ZIP64 records are
supported, including sizes and offsets beyond 4 GiB. Certain nonstandard ZIP
layouts or metadata cannot be rewritten; such edits
report an error without replacing the archive.
After a restart, a tab inside an archive returns to the containing source
folder rather than reopening the archive.

### Packing into archives

`Alt+F5` (or **Pack into archive…** in the command palette) packs the
selected items, or the one under the cursor, into a new archive in the
other panel's folder. Its window asks for the folder and the archive's
name: a folder's name, a file's name without its extension, or for several
items the name of the folder they are in. **Format** offers the kinds of
archive the plugins can make: ZIP, 7z, TAR, TAR.GZ, TAR.XZ, TAR.BZ2 and
TAR.ZST, and for a single file also GZ, XZ, BZ2 and ZST, which hold just that file and keep its whole name
(`notes.txt.gz`). Choosing a format changes the name's extension, and typing
an extension chooses the format. The formats are what the plugins say they
can make: the first time, the window asks them, which takes a moment, and
starts with ZIP if a plugin makes it.

If an archive of that name is already there, the line under the form says
so (`“site.zip” is there: the items are added to it`) and the button reads
**Add**: the items are added to it, with the same choices, and what it
holds stays. Names it already has are refused before anything is read
(`Already in the archive: docs, notes.txt`), as `F5` into an open archive
replaces nothing; folders that items only pass through (Keep their
folders) merge with those there. If the archive was changed meanwhile,
nothing is written. A GZ or XZ holds one file, so nothing can be added to
one. Whether it's there is known while you type for local folders and for
folders a tab shows; elsewhere it's found when packing starts, and the
archive is then refused as already there.

**Compression** is Store,
Fast, Normal (the default) or Best, as far as the format has them (TAR has
none, GZ and XZ have no Store); in a ZIP, files that don't get smaller are
stored as they are. For a single folder, **Without the top folder**
(`Alt+W`) packs what it holds rather than the folder itself. Last, when a
folder is among the items, **Skip inside the folders** is a line that says
what is skipped (`nothing skipped`) and opens the field (`Alt+S`, which
puts the keyboard there, or closes it again), as Size and date does in
Find files; it starts closed. It leaves out names inside the folders:
separated by spaces, a folder ending with `/` (`.git target/ *.tmp`), as
after `|` in the filter. A folder left out isn't read at all; a selected
item always goes in. When the archive is made, the message says how many
items Skip left out, naming the first few. The window remembers the
format, the compression and Skip for next time. Symbolic links inside
folders are left out.

`Alt+Shift+F5` (or **Move into archive…**) does the same and then deletes
the originals: its window has **Delete the originals once the archive is
written** (`Alt+D`) checked, and the button says Move. `Alt+F5`'s window
has the same checkbox, unchecked; it is offered where the originals can be
removed safely, as for `F6` into an archive: local files (from one folder:
search results from several can't be moved), and plugins that remove only
what wasn't changed. The originals go only once the archive is written and
checked, and only those unchanged since they were read; if any can't go,
the window says so and the archive stays. When moving, Skip isn't offered
and links are refused rather than left out, so a folder goes whole or not
at all, and an archive can't go into a folder that is moved. Moved rows
leave the panels at once.

With several items, **Each into its own archive** (`Alt+E`) packs every
item into an archive of its own, named as for one item (`docs.zip`,
`notes.zip`; a GZ or XZ keeps the file's whole name, `notes.txt.gz`, and is
offered when all the items are files). The name field gives way to a
preview (`Archives: docs.zip, notes.zip and 3 more`), and names that would
repeat are refused. Compression and Skip apply to each; **Without the top
folder** to each folder; when moving, each item's originals go once its own
archive is written. An archive that is there already is added to, and the
preview says how many are. One window packs them all, saying which one it
is on (`2 of 5 · docs.zip`); if it stops or fails midway, the archives made
so far stay, and the window names them.

Items of search results go in with their folders (when some are in folders
below the searched one): each at its path from the searched folder (`src/app/pack.rs`), so files of the same name in
different folders stay apart. A file inside a selected folder goes in once,
with the folder. The archive is named after the searched folder. Turning off
**Keep their folders** (`Alt+K`) puts them all at the archive's root; if two
would then share a name (case ignored), the window lists them and packs
nothing until it's on again or fewer are selected. Items found inside
archives can't be packed from the results; open their archive first.

Items can come from any plugin that can read files (local files, SFTP, S3,
an open archive), and the archive can go to any folder that can be written
(not into an open archive: to add items to one, copy them into it with F5). Files keep their modification times, and
local files on Linux and macOS their permissions. The archive is written
in a temporary file first, so packing needs temporary space for the items
and the archive, and nothing appears at the destination until it is
complete: Stop (or `Esc`) leaves nothing behind, and an existing file of
that name is never replaced (only added to, as above). While it runs, the window counts the items,
then shows how many files and bytes have been read and which file, then
"Writing the archive…" while the plugin compresses (it can't say how far
along it is). When it is done, the panels showing the
folder are read again with the cursor on the archive.

Files copied into a ZIP archive with `F5` are compressed the same way (at
Normal), and keep their modification times too.

### Extracting archives

`Alt+F9` (or **Extract archives…** in the command palette) extracts the
selected archives, or the one under the cursor, into the other panel's
folder. Any archive that opens with Enter can be extracted: ZIP, TAR,
TAR.GZ, TAR.XZ, TAR.BZ2, TAR.ZST, GZ, XZ, BZ2, ZST, 7z, RAR and ISO, and archives inside other archives.
Selected folders are left out. Its window asks for the folder and one more
thing, which it remembers for next time:

* **Into a folder of its own** (`Alt+F`, on at first): each archive goes
  into a new folder named after it without its extension (`xcmd.zip` →
  `xcmd`, `src.tar.gz` → `src`), unless it holds a single item, which then
  goes straight into the folder (`notes.txt.gz` → `notes.txt`, an archive
  of one folder → that folder). Off: what it holds goes straight in.

If a file is there already, the window shows both files' size and date and
asks, as Copy does: Overwrite (the default), Overwrite if older, or Skip;
tick "Do the same for the rest" to answer once for all. A folder that is
there already is extracted into. A folder in the way of a file stays.

The archives can be on any plugin that can read files and the folder on any
that can write (not into an open archive). Files keep their modification
times. Each file is written in full before it is put in place, so Stop (or
`Esc`) never leaves half a file; what was extracted before stays. Symbolic
links inside archives are left out, and the message at the end says how
many files were extracted, overwritten, kept and left out. When done, the panels showing
the folder are read again with the cursor on what came out of the first
archive.

### 7z archives

The bundled 7z provider opens `.7z` files and recognizes the 7z signature.
It reads solid and non-solid archives, including nested archives. Opening a
remote archive first copies it to temporary storage. Entry reads decode and
verify the data, including earlier entries in the same solid block.

Edits use the same conditional write-back as ZIP, but are deliberately
conservative: the provider first checks that the original can be reproduced
byte-for-byte using its supported metadata. Many otherwise readable 7z
archives, including archives created by other tools, may therefore be
read-only. Encrypted archives and special entries cannot be rewritten;
encrypted and link entries, and streamed entries without an entry or block
checksum, cannot be read as files. Rewriting decompresses
and recompresses data and can require substantial temporary disk space. The
decoder's header and dictionary memory limits are each 256 MiB.

`Alt+F5` makes new 7z archives, which can always be edited again. Their
files are compressed with LZMA2 at 7-Zip's levels 1 (Fast), 6 (Normal) and 9
(Best), or stored (Store), each file on its own (not solid). Files added to
an existing archive are compressed at Normal.

### RAR archives

The bundled RAR provider recognizes `.rar` names and RAR 1.3, RAR 4 and RAR 5
signatures. It reads supported RAR 1.3–7 archives, including solid and nested
archives, after copying the source to temporary storage. Files are decoded and
checked before they are read. Encrypted entries, links, split-volume members,
and entries without a supported checksum cannot be read as files. Archives with
non-UTF-8 names, encrypted headers or unsupported formats report an error.

Single-volume RAR 5/7 edits are conditional and conservative: the provider
rejects archives with metadata it cannot preserve, including trailing data,
recovery or quick-open records, special entries and locked archives. Many
otherwise readable archives made by other tools, and all legacy RAR archives,
are therefore read-only. Rewrites check both metadata and decoded contents
before publication. They may require substantial temporary disk space and
are limited to 10,000 entries. Decoder workspace and dictionary limits are
256 MiB; archive and member comments are limited to 16 MiB when editing.

### Disc images (ISO)

Enter or `Ctrl+PgDn` on an `.iso` file opens it as a folder, read-only:
copy, view and extract its files, or search it with Find Files. The
provider reads UDF (1.02 to 2.60, including the metadata partitions of
Blu-ray discs) where an image has it, as DVD, Blu-ray and Windows install
images do; otherwise ISO 9660 with Rock Ridge names, permissions and times,
then Joliet names, then plain ISO 9660 names (without their `;1`). Files
larger than 4 GB, in several extents, are read whole. Opening an image reads
only its directories; a file's bytes are read where they are, also when the
image is on S3 or SFTP or inside another archive.

Not read: symbolic links and device files (listed, but not opened), hard
disk images (`.img`, `.vhd`), packet-written discs (UDF virtual
partitions), and HFS hybrid parts of Mac discs. Images are recognized by
their `.iso` extension.

### Virtual disks (VHDX)

Enter or `Ctrl+PgDn` on a `.vhdx` opens it read-only. Fixed and dynamic
images can contain an unpartitioned filesystem or GPT/MBR partitions,
including MBR logical partitions. NTFS, FAT/FAT32 and ext4 are supported.
An image with multiple partitions shows each as a numbered folder; opening
an unsupported or encrypted partition reports an error.

Directories and file ranges are read on demand, including over remote
sources. A disk that is in use, or wasn't closed cleanly, opens as it was
last written to the image: its VHDX log is applied in memory and the file is
never changed. Recent changes may be missing. When a local image changes it
is read again by itself, and only a change of the very file being read or
copied stops that file with an error; refresh a folder to see its changes.
An image inside another archive or on a server must be opened again after it
changes. Differencing disks are not supported.
NTFS compressed or encrypted files, filesystem links and special files
cannot be opened; names that cannot be represented by the container
protocol are reported as errors. A directory is limited to one million
entries and 64 MiB of names.

### TAR and compressed streams

`Ctrl+PgDn` also opens TAR, GZ, XZ, BZ2 and ZST files with the TAR, gzip,
XZ, bzip2 and Zstandard providers. TAR.GZ/TGZ, TAR.XZ/TXZ, TAR.BZ2/TBZ2/TBZ
and TAR.ZST/TZST open directly at the TAR contents;
the TAR implementation is shared with the standalone TAR provider. A
single-file GZ, XZ, BZ2 or ZST stream shows one file named after the compressed file
without its extension. Its contents can be replaced, but it cannot contain
additional files or folders.

TAR files with POSIX or GNU ustar headers can also be recognized by their
signature at byte offset 257, even without a `.tar` extension. Older TAR
formats and empty TAR files still rely on the extension. Archive search
selects files by extension, including for TAR.

These formats are decompressed or copied to temporary files before browsing,
including for remote sources, so opening them needs disk space proportional to
the uncompressed data. Edits use the same conditional write-back as ZIP.
TAR entries with extended metadata are preserved; some changes to those
entries are rejected when their metadata cannot safely be updated. TARs
containing hard links cannot be rewritten; sparse entries, global PAX metadata,
and extended metadata over 1 MiB cannot be opened. XZ decoding is limited to
512 MiB of decoder memory per block, and Zstandard to windows of 2 GiB
(`zstd --long=31`). Several bzip2 streams one after another (as pbzip2 and
lbzip2 write them) and several Zstandard frames read as one file; such a
file is rewritten as a single stream. Symbolic
links are preserved but cannot be read as files. Concatenated gzip members and
gzip streams with special header fields can be read but not rewritten. Errors
in preparing these unsupported edits leave the original archive unchanged;
commit errors may require inspecting the source.

## Keys

On macOS, `Cmd` takes the place of `Ctrl` in these keys, except for the
terminal's ``Ctrl+` `` and `Ctrl+O`, which use Control there too. Settings →
**Keyboard** lists them by group, as they are pressed on your system.

To change a command's keys, click it there: **New key** records the next key
you press, × removes one, and ↺ goes back to the defaults. A key another
command has is taken from it only after you confirm. Commands without keys can
be given some too. The changes are saved in the settings file, where a
command's list replaces its default keys:

```toml
[app.keys]
edit = ["F4", "Ctrl+E"]
refresh = []              # no keys
go-home = ["Alt+Home"]
```

`Ctrl` there means `Cmd` on macOS. Keys that move or select in the lists, type
text, zoom or use the clipboard can't be given to commands. The table shows the
defaults.

| Key                         | Action                         |
|-----------------------------|--------------------------------|
| `Ctrl+Shift+P`, `Ctrl+P`, `F1` | Command palette             |
| `↑ ↓ PgUp PgDn Home End`    | Move                           |
| `Ctrl+Home`, `Ctrl+End`     | First / last item              |
| `←` / `→`                   | Scroll the columns sideways, when wider than the panel |
| `Enter`, double-click | Open folder, archive as a folder, or file with its default app; in search results: go to the item |
| `Ctrl+PgDn` | Open folder, or browse a file with a matching container plugin |
| `Backspace`, `Ctrl+PgUp`, `Alt+↑`  | Parent folder (`Alt+↑` not in compare mode) |
| `Alt+←` / `Alt+→`, mouse back / forward buttons | Back / forward in the tab's history |
| `Alt+↓` | The tab's history as a list (not in compare mode) |
| `Tab`                       | Switch panel                   |
| `Ctrl+L`, double-click address | Go to path (also `~/…` and paths relative to the current folder) |
| `Alt+F1` / `Alt+F2`, path's icon | Drives and places of the left / right panel (current tab) |
| ▾ after +                   | Drives and places, in a new tab |
| `Ctrl+D` / `Ctrl+Shift+D`    | Bookmarks / add bookmark… |
| `Ctrl+R`                    | Refresh                        |
| `F5`                        | Copy to the other panel        |
| `F6`                        | Move to the other panel        |
| `Shift+F5`                  | Copy within the folder (new name) |
| `Shift+F6`                  | Rename / move from the item's folder |
| `Alt+F5`                    | Pack into a new archive (ZIP, 7z, TAR, TAR.GZ, TAR.XZ, TAR.ZST…) in the other panel's folder |
| `Alt+Shift+F5`              | Move into an archive: pack, then delete the originals |
| `Ctrl+Shift+F5`             | Create a symbolic link to the item in the other panel's folder |
| `Alt+F9`                    | Extract the archives into the other panel's folder |
| `F3`                        | View the file in a window (with the quick view open: its file) |
| `Shift+F3`                  | Quick view in the other panel, following the cursor (again: close) |
| `Ctrl+F3` / `Ctrl+Shift+F3` | Compare two files (selected, or the one under the cursor with the file of its name in the other panel) in a window / in the panels |
| `Alt+↓` / `Alt+↑`, `N` / `Shift+N` | Comparing files: next / previous change |
| `F4`                        | Edit the file (files of plugins: in a copy, written back when saved) |
| `Shift+F4`                  | Edit a file by name, created empty if there is none |
| `F7`                        | New folder                     |
| `Alt+F7`                    | Find files (see above)         |
| `Shift+Enter`               | Open a file with its default app (also an archive, or one found by a search) |
| `F2`                        | Rename                         |
| `Ctrl+M`                    | Multi-rename the selected items (or all) |
| `Ctrl+Shift+M`              | Undo the last multi-rename     |
| `Alt+Enter` (macOS: also `Cmd+I`) | Properties of the selected items (or the one under the cursor) |
| `Ctrl+Z`                    | Undo the last change of properties |
| `Insert`, `Space`           | Select / deselect (Insert also moves down; Space on a folder calculates its size) |
| `Alt+Shift+Enter`           | Calculate folder sizes (selected, or all) |
| `Shift+F2`                  | Compare the panels' folders (again: stop comparing) |
| `Alt+↓` / `Alt+↑` (compare mode) | Next / previous changed file |
| `Shift`+arrows, `Shift+click`, `Ctrl+click` | Select a range / one item |
| `Ctrl+A`, `Ctrl+Shift+A`, `Esc` | Select all / nothing (`Esc` with nothing selected: clear the filter) |
| Letters, digits…, `Ctrl+S`  | Search (see above)             |
| `/`                         | Search with a regular expression |
| `Ctrl+F`                    | Filter the list (also from the search box) |
| `+`, `-`, `*`               | Select / deselect by pattern, invert |
| `Ctrl+C`, `Ctrl+X`, `Ctrl+V` | Copy / cut to the clipboard, paste (macOS: also `Cmd+Option+V` to move) |
| `F8`, `Del`                 | Delete (to the Recycle Bin / Trash) |
| `Shift+F8`, `Shift+Del`     | Delete permanently             |
| `Ctrl+H` (macOS: `Cmd+Shift+.`), `Alt+.` | Show/hide hidden files |
| `Ctrl+U`                    | Swap panels                    |
| `Ctrl+←` / `Ctrl+→`         | Open the folder under the cursor in the left / right panel (see below) |
| `Ctrl+T`                    | New tab (same folder)          |
| `Ctrl+↑`, middle-click folder | Open folder in new tab (middle-click: in the background; `Shift`: switch to it) |
| Middle-button drag / middle-click | Autoscroll the list      |
| Drag / double-click the gap between panels | Resize panels / make them equal |
| `Ctrl+W`, middle-click tab  | Close tab                      |
| `Ctrl+Shift+T`              | Reopen closed tab              |
| `Ctrl+Tab`, `Ctrl+Shift+Tab` | Next / previous tab           |
| `Ctrl+Shift+PgUp` / `PgDn`, drag tab | Move tab left / right |
| `Ctrl+1` … `Ctrl+8`, `Ctrl+9` | Go to tab n / last tab       |
| `Ctrl++` / `Ctrl+-` / `Ctrl+0` | Zoom in / out / reset      |
| `Ctrl`+mouse wheel, pinch   | Zoom in / out (10 % per notch) |
| `` Ctrl+` ``                | Show, focus or hide the terminal line |
| `Ctrl+O`                    | Expand the terminal / back to the panels |
| `Ctrl+Enter` / `Ctrl+Shift+Enter` | Insert the item's name / full path into the terminal |
| `Ctrl+,`                    | Settings (also the gear in the status bar) |
| `Ctrl+Q`                    | Quit                           |

Click a column header to sort; click it again to reverse.

The status bar shows the running background tasks: folder reads, Version
lookups, opening archives, copies for editing, file operations, folder sizes,
Find files, compare runs and update downloads. Click **Tasks** to see them and
cancel any of them. A folder whose
read was cancelled keeps what was read so far; `Ctrl+R` reads it again.

Hold the mouse wheel button over a list and move the mouse up or down to
scroll, or sideways when the columns are wider than the panel (there is a
scrollbar under the rows); the further from the starting point, the faster. A middle-click that
is not on a folder starts autoscroll that keeps going without holding the
button; any click, key or wheel turn stops it.

## Layout

```
crates/
  xcmd-protocol      wire types + tiny dependency-free JSON (shared by host and Rust plugins); README.md
                     is the plugin protocol
  xcmd-core          GUI-independent core: plugin host, listing model (merge/sort/filter), LRU dir cache,
                     the viewer's model (block reads, line map)
  xcmd-container     shared archive provider and transactional editing primitives
  xcmd-plugin-local  local file system plugin (lib + standalone binary); PE version reader
  xcmd-plugin-s3     S3 and compatible object-store plugin
  xcmd-plugin-sftp   SSH/SFTP plugin with saved connections and OS credentials
  xcmd-plugin-mssql  Microsoft SQL Server plugin: databases and objects as folders, scripts, rows, a SQL console
  xcmd-plugin-mysql  MariaDB and MySQL plugin: databases and objects as folders, scripts, rows, a SQL console
  xcmd-plugin-kit    what network plugins share: request loop, forms, saved connections, passwords,
                     file systems on servers, TLS with pinned certificates, the SQL console and grid
  xcmd-plugin-ftp    FTP and FTPS plugin
  xcmd-plugin-webdav WebDAV plugin (Nextcloud, ownCloud, NAS…)
  xcmd-plugin-smb    SMB (Windows file sharing) plugin
  xcmd-plugin-adb    Android devices over adb
  xcmd-plugin-cloud  OneDrive, Dropbox and Google Drive (three executables)
  xcmd-plugin-zip    ZIP archive engine and container provider (in development)
  xcmd-plugin-7z     7z archive engine and container provider
  xcmd-plugin-rar    RAR archive engine and container provider
  xcmd-plugin-tar    TAR archive engine and container provider
  xcmd-compressed    shared compressed-stream provider infrastructure
  xcmd-plugin-gz     gzip provider
  xcmd-plugin-xz     XZ provider
  xcmd-plugin-bz2    bzip2 provider
  xcmd-plugin-zst    Zstandard provider
  xcmd-plugin-iso    ISO 9660 and UDF disc image provider (read-only)
  xcmd-plugin-vhdx   VHDX virtual disk image provider (read-only)
  xcmd               the egui/eframe application
  xcmd-cli           the terminal interface; also packages plugins for releases
packages/            the plugin packages' manifests (plugin.json)
docs/                website, documentation and install scripts
assets/              application icon: icon.svg (source), icon-small.svg (16–32 px),
                     png/ (16–1024 px), icon.ico (Windows), icon.icns (macOS)
examples/plugins/    plugins in other languages
scripts/             release tooling (third-party license notices, plugin catalog)
tests/               test of the Windows install script
vendor/              patched copies of dependencies (tiberius-ng)
```

### Architecture in brief

* `PluginHost` spawns the plugin, writes requests to its stdin, and reads
  responses on a background thread into a channel. It wakes the UI only
  when new data arrives after the UI last drained the channel, so the
  window sleeps while idle.
* Each panel owns a `Listing`: rows plus a sorted and filtered view. Cached
  rows start out *stale* and are drawn dimmed. Fresh items replace or extend
  them. On `done`, stale rows that weren't seen again are dropped. The view
  is re-sorted at most every 100 ms while loading. The cursor stays on the
  same item by name, and going up selects the folder you came from.
* `DirCache` is an in-memory LRU of listings keyed by (plugin, path) and
  capped at 400 folders and about 128 MB of rows (estimated). Listings move
  between panel and cache instead of being copied: opening a folder takes its
  entry, leaving puts the panel's rows back, so a cache hit is free even for
  huge folders. Leaving a folder that is still loading cancels the request
  and caches the partial result. A `not_found` error drops the folder and
  everything cached below it.

* The viewer's `Doc` keeps the 256 most recent 64 KB blocks of a file and,
  for every block ever read, how many lines start in it (in Fenwick trees,
  so prefix sums are O(log n)). From that it maps byte offsets to line
  positions and back, estimating the parts not read from the average line
  length so far. The scroll position is a byte offset, so a better
  estimate moves the scrollbar thumb but never the text. A line with no
  newline for a whole block is broken at the block's end, so finding where
  a line starts never needs more than two blocks.
* Syntax highlighting (`highlight.rs`) tokenizes rows on a worker thread,
  a chunk of at most 256 KB at a time. It keeps the grammar state at the
  start of every 64th row reached from the file's start, so going back or a
  page on only takes a few rows. After a jump far into a file, the rows on
  screen are first colored from a guess (the grammar started 200 rows
  earlier). Exact states then catch up for up to 4 MB.

## Icon

The icon is a diskette, drawn in `assets/icon.svg`, with a simplified
`icon-small.svg` for 16–32 px. The window and taskbar icon is set at run
time on every platform. On Windows, `crates/xcmd/build.rs` also embeds
`icon.ico` into `xcmd.exe` (via the `winresource` crate) so Explorer and
shortcuts show it. If the Windows SDK resource compiler is missing, the
build still succeeds with a warning.

## License

Cross Commander is licensed under the GNU General Public License, version 3
or (at your option) any later version; see [LICENSE](LICENSE). This covers
the app, the core, the command-line interface and the bundled plugins.

The plugin protocol crate, [`xcmd-protocol`](crates/xcmd-protocol), is
licensed under either of [MIT](crates/xcmd-protocol/LICENSE-MIT) or
[Apache-2.0](crates/xcmd-protocol/LICENSE-APACHE), at your option, so that
plugins under any license can be built on it. Plugins run as separate
programs and talk to xcmd only over the protocol, so a plugin of your own
doesn't have to be licensed under the GPL.

Release packages include `THIRD-PARTY-LICENSES.txt` with the licenses and
notices of the third-party components built into the app and plugins.
