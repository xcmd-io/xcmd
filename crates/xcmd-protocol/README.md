# Cross Commander plugin protocol (v1)

A plugin is any executable. Cross Commander (xcmd) starts it as a child
process and talks to it over **stdin/stdout, one JSON object per line**
(UTF-8, terminated by `\n`, no newlines inside a message). stderr is not
read by xcmd and can be used for logging.

The design goals are *simple* (any language with a JSON library can implement
a plugin in ~50 lines, see `examples/plugins/listdir/listdir.py`) and *fast* (results
stream in batches, so the UI can show the first items after a few
milliseconds while a slow source is still being read).

## Message flow

```
xcmd  ──request──▶  plugin            every request has a client-chosen "id"
xcmd  ◀─response──  plugin            0..n partial responses with the same "id",
xcmd  ◀─response──  plugin            then exactly one final "done" or "error"
```

* Requests may be sent before earlier ones finish. A plugin may process them
  concurrently and interleave their responses; xcmd routes them by `id`.
* Unknown members must be ignored by both sides (forward compatibility).
* Unknown `op`s must be answered with an `error` (when they carry an `id`).
* When stdin is closed the plugin should finish (or drop) outstanding work and
  exit.

### Paths

Paths are opaque strings owned by the plugin, and **the plugin normalizes
them**. A `list` request may carry a path in any form the user typed:
relative to an optional `base`, with `.` and `..`, `~`, doubled or trailing
separators, and on Windows `/` for `\` or the wrong letter case. Before
anything else, the plugin answers with a `location` response holding the
normalized path and its parent. xcmd then uses that path everywhere: in the
path bar, the tab name, the cache key and the saved tabs. Normalizing an
already normalized path must return it unchanged.

xcmd builds child paths itself, using the separator announced in `hello`:

* the child of `P` named `N` is `P + N` if `P` ends with the separator,
  otherwise `P + sep + N`; the child of `""` named `N` is `N`;
* the parent comes from the plugin, in `location` (and `done`).

The local plugin's rules: `.` and `..` are resolved textually, so symbolic
links and junctions stay as entered, as with a shell's `cd`. `~` expands to
the home folder, and duplicate and trailing separators are removed. On
Windows, the drive letter is upper-case, `C:` means `C:\`, `\\?\`
prefixes are dropped, UNC paths are kept, and every folder name gets its
real letter case from the disk.

`""` is a virtual top level. The local plugin uses it on Windows for the list
of drives (`C:\`, `D:\` …), whose parent is `""`.

## Requests

### `hello` — handshake (always first, `id` 0)

```json
{"id":0,"op":"hello","protocol":1}
```

The plugin may send `progress` while initializing before its response:

```json
{"id":0,"type":"hello","name":"Local files","protocol":1,"sep":"\\",
 "home":"C:\\Users\\me","local":true,
 "ops":["mkdir","rename","delete","trash","copy","move","roots","size","write_compare"],
 "names":{"forbidden":"<>:\"/\\|?*","reserved":["CON","PRN","AUX","NUL","COM1","LPT1"],
          "no_trailing":". ","max_len":255,"case_sensitive":false},
 "columns":[
   {"key":"name","label":"Name","type":"name"},
   {"key":"ext","label":"Ext","type":"ext","width":56},
   {"key":"version","label":"Version","type":"version","width":96,"visible":false,"lazy":true,"exts":["dll","exe","sys"]},
   {"key":"size","label":"Size","type":"size","width":72},
   {"key":"modified","label":"Modified","type":"datetime","width":118}]}
```

| member   | meaning                                                         |
|----------|-----------------------------------------------------------------|
| name     | Display name                                                    |
| version  | Optional: the plugin's own version, shown with its name in messages about it (`"1.4.2"`) |
| protocol | Protocol version the plugin speaks                              |
| sep      | Path separator                                                  |
| home     | Path to open first                                              |
| root_name | Optional label for the empty root's tab and panel title; defaults to `Drives` for local plugins and the plugin's name otherwise. Use the same name as the `roots` group. |
| root_icon | Optional icon for the empty root's tab and places heading: `computer` (the local plugin's), `drive`, `bucket`, `terminal`, `database`, `globe` (servers on the internet), `network` (shared folders), `phone`, or `cloud` (cloud drives). Unknown or omitted icons use `drive`. |
| columns  | The columns, in display order (see below)                      |
| root_columns | Optional columns of the top level (`""`: drives, saved connections, profiles) when they differ from `columns`; same form. Omitted or empty: the top level shows `columns` |
| root_item_icon | Optional icon of the top level's items (saved connections); see layouts below |
| layouts  | Optional other sets of columns, for folders whose `location` names them (a database's tables, a table's columns); see below |
| ops      | Optional operations the plugin implements: `read` for viewing remote files, `write` for revision-conditional writes, `write_compare` for byte-conditional writes, `container_rewrite` for rewriting a mounted container, `remove_if_revision` for conditional file removal and empty-folder removal, `mkdir`, `rename`, `renames` for renaming many items in one request, `symlink` and `hardlink` for creating symbolic and hard links with `link`, `delete`, `trash` if `delete` can move items to the trash, `copy`, `move`, `roots`, `reorder` if it keeps the order the user gives its top level's items, `shell`, `size`, `size_subfolders` if `size` can also report subfolders' totals, `mtime` for setting modification times, `props` and `set_props` for reading and changing the properties it declares in `props`, and `principals` for listing users and groups |
| names    | Which names it accepts for new and renamed items (see below)    |
| local    | `true`: its paths are paths in this computer's file system (default `false`). xcmd then opens and edits files in place, with the system's default app or the editor, and lets items be dragged into other programs. Files of other plugins are opened and edited in temporary copies (see [How xcmd uses the protocol](#how-xcmd-uses-the-protocol)) |
| container | Optional container-provider identification rules (see below). Absent for ordinary filesystem plugins. |
| props    | Optional: the properties it can tell about items, for the Properties window (see [Properties](#properties-props-set_props-and-principals)) |

#### Container providers

A container provider advertises, for example,
`"container":{"extensions":["zip","jar"],"signatures":[{"bytes":"504b0304"},{"bytes":"504b0506"}]}`.
Extensions omit the dot and are matched case-insensitively. Signatures are
alternative hexadecimal byte sequences; each has an optional non-negative
integer `offset` from the start of the file, defaulting to zero. For example,
`{"offset":257,"bytes":"757374617200"}` matches bytes at offset 257.
Sequences must be nonempty, even-length hexadecimal, and fit entirely within
the first 4096 bytes. A matching extension **or** signature identifies a
candidate; matching content takes precedence over extension-only matches.
Ambiguous matches are reported.

To discover rules before opening a file, xcmd launches providers without
arguments, sends the usual `hello`, and reads the usual `hello` response
without mounting an archive. Standalone plugins are named
`xcmd-plugin-<id>` next to xcmd; those advertising `container` can provide
containers. A plugin that fails its handshake is logged and skipped.
The built-in ZIP provider has an existing
`xcmd-plugin-zip` standalone override. When mounting, xcmd starts the chosen
provider with a private immutable snapshot path, or without arguments with
the private `XCMD-RANGE-1` configuration on stdin before the protocol handshake.
Providers must support both launch modes. Writable providers advertise
`container_rewrite` and implement the transaction below. The provider owns
the container format; xcmd commits its resulting bytes through the parent
plugin and remounts the same provider.

A writable provider that can also make **new** containers adds `create` to
its rules, with the extensions it creates (without the dot; the longest one
a name ends with decides, so `tar.gz` beats `gz`), the compression levels it
accepts (see `options` below; empty: none), and, in `one_file`, those of its
extensions that hold exactly one file (offered only for a single file).
xcmd offers the extensions as formats, so list the usual name of each
format, not every alias (`tar.gz`, not also `tgz`):

```json
"container":{"extensions":["zip","jar"],"signatures":[{"bytes":"504b0304"}],
             "create":{"extensions":["zip"],"levels":["store","fast","normal","best"]}}
"container":{"extensions":["gz","tgz"],"signatures":[{"bytes":"1f8b"}],
             "create":{"extensions":["tar.gz","gz"],"levels":["fast","normal","best"],"one_file":["gz"]}}
```

To create one (Pack into archive, `Alt+F5`), xcmd starts the provider with an
**empty** snapshot, which it must treat as an empty container of its format
(`XCMD_CONTAINER_NAME` is the new name), sends one `container_begin` with
everything that goes in, and writes the result to the destination only if
there is nothing there yet.

Rust providers can use `xcmd_protocol::container_range::RangeSource` to read
the private range configuration as a seekable source. The optional
`XCMD_CONTAINER_NAME` environment variable provides the original filename;
providers must not treat it as a filesystem path.

#### Names

xcmd checks names against these rules **as the user types**, so a mistake
shows up before anything is sent. The plugin still checks every name it
receives (and may refuse it with `invalid_name`). All members are optional.

| member         | meaning                                                         | default |
|----------------|-----------------------------------------------------------------|---------|
| forbidden      | Characters a name may not contain                               | `sep`   |
| reserved       | Names not allowed, with or without an extension (`CON`, `con.txt`), compared ignoring case | none |
| no_trailing    | Characters a name may not end with                              | none    |
| max_len        | Longest name, in characters                                     | none    |
| case_sensitive | `false`: `a.txt` and `A.TXT` are the same item                  | `true`  |

Empty names, `.`, `..` and control characters (U+0000–U+001F, U+007F) are
never valid. The local plugin declares the Windows rules above on Windows,
`/` only and case-insensitive on macOS, and `/` only elsewhere, with 255
characters at most everywhere.

#### Columns

**The plugin decides which columns exist.** xcmd knows a column only by its
`key` (used for sorting and for the user's saved column settings) and its
`type`, which decides how values are formatted, aligned, sorted and totaled.
The user chooses which of them are shown, in what order and how wide; what
the plugin declares is the default. Keep a column's `key` the same from one
version of the plugin to the next, since saved settings refer to it (a
renamed key loses them). Use letters, digits, `_`, `-` and `.`: a key with
spaces, `:`, `#` or `;`, or starting with `-`, can't be saved and keeps its
default.
Plugins send **raw values** and xcmd formats them, so every plugin looks the
same: sizes as "1.2 MB", dates in local time.

| member   | meaning                                                         | default |
|----------|-----------------------------------------------------------------|---------|
| key      | Identifier (required)                                           |         |
| label    | Header text                                                     | key     |
| type     | see below                                                       | `text`  |
| width    | Preferred width in points; the name column takes the rest       | by type |
| visible  | Shown by default (the user can show or hide it)                 | true    |
| sortable | Can be sorted by                                                | true    |
| lazy     | Expensive: not sent with items, fetched with `details` for rows on screen | false |
| exts     | For lazy columns: only files with these (lower-case) extensions | all     |
| folders  | For lazy columns: folders have it too (`exts` is for files only) | false   |

| type       | value sent                       | shown as / behavior                          |
|------------|----------------------------------|-----------------------------------------------|
| `name`     | none (from the item's `n`)       | icon + name; without the extension while an `ext` column is shown |
| `ext`      | none (derived from `n`)          | the part after the last dot; not for folders, dot-files (`.gitignore`) or a trailing dot |
| `text`     | string                           | as is; sorted naturally, ignoring case        |
| `number`   | number                           | right-aligned, sorted by value                |
| `size`     | bytes                            | "1.2 MB", right-aligned; summed in the panel footer |
| `datetime` | seconds since the Unix epoch     | local date and time                           |
| `version`  | string                           | sorted part by part (`9.1` < `10.0.2`)        |

**The top level can have columns of its own** (`root_columns`): what is
worth showing about drives, connections or profiles is rarely what is worth
showing about files. The items `list` sends for `""` then carry the values of
`root_columns`' inline columns, as a folder's carry those of `columns`. The
user sets them up apart from the folders' columns, and they have no column
sets. If the top level has `size` columns, folder sizes added up by xcmd
show in the first. Keep what needs a slow look (a drive's label and space)
lazy, so the list shows at once; the top level's items are folders, so such
columns need `"folders":true`. Examples: the local plugin on Windows declares
Name, Label, Type, Size and Free for its drives, with only Type inline; SFTP,
Name, Address and Server key; S3, Name, Region and Endpoint.

**Other folders can have columns of their own too** (`layouts`), when what
a plugin lists differs from folder to folder: a database plugin's databases,
tables and a table's columns are worth different columns. Each layout has a
`key`, a `label` for menus (the key if omitted) and `columns`, in the same
form as `columns`; a folder uses one when its `location` names it by `key`:

```json
"layouts":[{"key":"tables","label":"Tables","columns":[
              {"key":"name","label":"Name","type":"name"},
              {"key":"rows","label":"Rows","type":"number"},
              {"key":"size","label":"Size","type":"size"}]},
           {"key":"columns","label":"Columns","columns":[
              {"key":"name","label":"Name","type":"name"},
              {"key":"type","label":"Type","width":120}]}]
{"id":7,"type":"location","path":"/prod/Sales/Tables","parent":"/prod/Sales","layout":"tables"}
```

That folder's items then carry the values of the layout's inline columns.
Like the top level's, a layout's columns are set up by the user apart from
the others, and have no column sets; xcmd keeps them by `key`, so keep keys
the same from one version to the next. A `location` naming no layout, or
one not declared, gets `columns` (or `root_columns` at the top level). The
key `""` is the top level's and can't be declared as a layout. A layout
with `"rows":true` says that the folders listed in its folders can be
viewed as tables (a database's tables, see [`rows_open`](#rows_open--a-folders-rows-as-a-table)).
A layout with `"ordered":true` says that its folders' items come in an
order of the plugin's, which means more than their names (a database's
kinds of objects, as SQL Server Management Studio shows them): xcmd shows
such a folder in that order, with no column sorted, whenever it is
entered; a sort the user picks there lasts until it is left, and a click
on Name sorts A to Z, Z to A, then back to the plugin's order.

A layout's `icon` says how its folders' items are drawn instead of as
folders and files, and `root_item_icon` (in `hello`) does the same for the
top level's: `server`, `database`, `table`, `view`, `procedure`,
`function`, `synonym`, `type`, `schema`, `user`, `column`, `key`, `index`,
`constraint` or `trigger`, drawn the way SQL Server Management Studio draws
them, or `phone` (a phone or tablet) in the same style. Unknown or omitted
icons are drawn as usual. A layout's `folder_icon`, one of the same names,
says how its folders themselves are drawn (`table`, for the folder of a
table's columns and keys): xcmd needs it for a tab opened on such a folder
when the folder above it wasn't listed. If any of a plugin's layouts has an
`icon`, its folders hold objects, not files, and those with no icon of their
own (a database's Tables, Views) are drawn as the outline of a folder.

Unknown types are shown as text. A text column given no `width` is as wide as its
longest value and its label need, within 40–320 points. The name column takes the room the others
leave, at least 100 points, and can't be hidden; when the columns are wider
than the panel, it scrolls them sideways. Folders always sort before files.

### `list` — read a directory

```json
{"id":7,"op":"list","path":"c:/windows/system32/.."}
{"id":8,"op":"list","path":"..\\Fonts","base":"C:\\Windows\\System32"}
```

`base` (optional) is the folder a relative `path` is resolved against.

Responses: one `location`, then any number of `items`, then `done`:

```json
{"id":7,"type":"location","path":"C:\\Windows","parent":"C:\\"}
{"id":7,"type":"items","items":[{"n":"System32","k":"d","v":[null,1715600000]},
                                {"n":"notepad.exe","k":"f","v":[201216,1715600000]}]}
{"id":7,"type":"done","path":"C:\\Windows","parent":"C:\\"}
```

Item members (short names keep large listings small):

| key | type   | meaning                                         | default |
|-----|--------|-------------------------------------------------|---------|
| n   | string | name (required)                                 |         |
| k   | string | `"d"` directory, `"f"` file                     | `"f"`   |
| v   | array  | values of the *inline* columns, by position     | all null |
| h   | bool   | hidden                                          | false   |
| l   | bool   | symbolic link / junction (`k` describes target) | false   |

The inline columns are those that are neither derived (`name`, `ext`) nor
`lazy`, in their declared order. For the local plugin that's `[size,
modified, attrs]` (and at its top level on Windows, `[type]`). Missing or trailing values may be omitted and are read as
`null`; a `null` cell is shown empty.

`parent` is `null` when `path` is the top. `layout` (optional) names the
layout whose columns the folder's items carry values of (see
[Columns](#columns)). If the path can't be normalized
at all (for example a relative path with no `base`), the plugin sends only an
`error` with code `invalid_path`. If it can be normalized but not read, the
plugin sends `location` and then `error`. Plugins should send the first batch
early (the local plugin sends 64 items, then up to 2048 items or every 40 ms).

### `details` — values of lazy columns

```json
{"id":9,"op":"details","path":"C:\\Windows\\System32","names":["kernel32.dll","user32.dll"],"columns":["version"]}
```

Responses — any number of `details`, then `done`:

```json
{"id":9,"type":"details","items":[{"n":"kernel32.dll","v":{"version":"10.0.22621.3958"}},
                                  {"n":"user32.dll","v":{"version":null}}]}
{"id":9,"type":"done","parent":null}
```

Answer every requested name, using `null` for values that don't exist, so
that xcmd knows not to ask again. xcmd only asks for items that are visible on
screen, so this can be arbitrarily expensive per item.

### `roots` — places to start from

```json
{"id":9,"op":"roots"}
```

Only if the plugin announced `roots`. xcmd's drive menu (the icon left of
a panel's path or Alt+F1 / Alt+F2 for the current tab, ▾ after a tab
strip's + for a new one) lists the places each plugin offers, as a node
per plugin: the local drives, an FTP plugin's saved sites…

Responses: one or more `roots`, then `done`:

```json
{"id":9,"type":"roots","group":"Drives","path":"","items":[
  {"path":"C:\\","name":"C:\\","label":"Local Disk","kind":"drive"},
  {"path":"Z:\\","name":"Z:\\","label":"Network Drive","kind":"network"}]}
{"id":9,"type":"roots","group":"Drives","path":"","items":[
  {"path":"C:\\","name":"C:\\","label":"Windows","kind":"drive"},
  {"path":"Z:\\","name":"Z:\\","label":"\\\\nas\\share","kind":"network"}]}
{"id":9,"type":"done","parent":null}
```

| member | meaning                                                         |
|--------|-----------------------------------------------------------------|
| group  | The heading the menu shows over these places (the plugin's `name` if empty) |
| path   | Optional location to `list` when the heading is selected; omit it for a nonselectable heading |
| items  | The places, in the order to show them                           |
| actions | Optional: what the plugin offers to do from its node, shown after the places (see [`root_action`](#root_action--an-action-from-the-drive-menu)) |

| item member | meaning                                                    | default |
|-------------|------------------------------------------------------------|---------|
| path        | What xcmd `list`s when the place is chosen (required)      |         |
| name        | Shown first, and typed to choose it from the keyboard (`C:\` by `c`) | path |
| label       | Shown after the name, dimmed: a volume label, a share, a description | none |
| kind        | What it is: `drive`, `removable`, `network`, `optical`, `home`, `root`, `folder`, `profile` (an account or a set of credentials), or another word. xcmd draws the place's icon by it: a `network` place is a network drive if the plugin is `local`, else a server; without a kind, or with one it doesn't know, a folder. A plugin's `root_item_icon` comes first. The plugin's top level, listed in a panel, draws the same items the same way | none |

Each `roots` is the whole list so far and replaces the one before, so a
plugin can answer at once with what it knows and again when something
slow (a volume label, a sleeping network drive) has been read.

The heading's `path` is independent of the item paths and remains available
when `items` is empty. It uses the same selection and new-tab shortcuts as
places. The local plugin uses `""` on Windows and `/` elsewhere; S3 and
SFTP use `/` to show their profiles or saved connections. SFTP's items are
the saved connections themselves, with paths such as `/My server`.

Each action is `{"id":"new-connection","title":"New connection…"}`: `id` is
what the plugin knows it by (required), `title` what the menu shows (the
`id` if omitted; end it with … if it asks for more). A node with actions
but no places can still be expanded, to them. Order them by use: the first
is also what F7 does at the plugin's top level (see
[`root_action`](#root_action--an-action-from-the-drive-menu)). The SFTP
plugin offers *New connection…*; the local and S3 plugins offer none.

The local plugin's places: on Windows the drives (heading "Drives"), with
their kind at once and their volume labels (for network drives the share)
in a second answer; CD drives are not read, so a disc doesn't spin up.
Elsewhere (heading "Places"): `/`, the home folder, and mounted volumes
(under `/media`, `/run/media` and `/mnt` on Linux, `/Volumes` on macOS).

### `root_action` — an action from the drive menu

```json
{"id":12,"op":"root_action","action":"new-connection"}
```

Does one of the actions the plugin's `roots` listed. The plugin may ask
with [forms](#forms) (a new connection's name, host and user…). It ends
with `done`, whose `path` is a place to show, if the action made one (xcmd
shows it in the tab the menu was for, or a new tab from ▾), or with
`error`: `cancelled` when the user cancelled its form (shown nowhere),
`unsupported` for an action it doesn't know.

F7 (New folder) at the top level (`""`) of a plugin that isn't `local`
sends `root_action` with the first action its last `roots` listed: there it
adds to the plugin's list, as SFTP's *New connection…* does. To know the
actions beforehand, xcmd sends `roots` when a tab shows that top level,
unless the drive menu has already asked.
The place `done` names is then not opened: the list is read again, with the
new item under the cursor (its last path component, as `/web` gives `web`).
A plugin without actions gets `mkdir` there as anywhere else, if it
supports it.

```json
{"id":12,"type":"form","q":1,"title":"New SFTP connection","message":"…",
 "fields":[{"key":"name","label":"Name","required":true},
           {"key":"host","label":"Hostname","required":true},…],
 "choices":[{"key":"save","label":"Save"}]}
{"id":13,"op":"form_answer","target":12,"q":1,"choice":"save","values":{"name":"web",…}}
{"id":12,"type":"done","path":"/web","parent":""}
```

### `reorder` — the user's order of the top level

```json
{"id":13,"op":"reorder","path":"","names":["web","db","backup"]}
```

Only if the plugin announced `reorder`. `names` are all the items of its
top level (`path` is `""`), each once, in the order the user put them in
(`Alt+↑` / `Alt+↓` in xcmd). The plugin keeps that order and lists its top
level in it from then on, in `list` and in `roots`; items added later go
after them. Answered with `done`, or with an error if the items changed
meanwhile (xcmd then reads the list again). xcmd shows such a list in that
order at first, with no column sorted; a third click on its Name header
goes back to it. The SFTP plugin keeps the order of its saved connections.

### `size` — add up what is in folders

```json
{"id":11,"op":"size","path":"C:\\Users\\me","names":["Documents","Music"]}
```

Only if the plugin announced `size`. `names` are folders of `path`; for
each the plugin adds up the files in it and in all its subfolders.

Responses: `size` for each name, as often as it likes while counting (the
total so far) and once with `complete` when the name is done; then `done`:

```json
{"id":11,"type":"size","name":"Documents","bytes":52428800,"files":1200,"folders":85,"complete":false}
{"id":11,"type":"size","name":"Documents","bytes":104857600,"files":2410,"folders":170,"complete":true}
{"id":11,"type":"size","name":"Music","bytes":0,"files":0,"folders":0,"complete":true}
{"id":11,"type":"done","parent":null}
```

| member   | meaning                                                         |
|----------|-----------------------------------------------------------------|
| name     | Which of the folders                                            |
| bytes    | The sizes of the files in it, added up                          |
| files    | How many files (links count as files)                           |
| folders  | How many folders in it (not counting itself)                    |
| complete | The whole folder has been counted                               |
| partial  | Optional, with `complete`: something in it couldn't be read, so the total is short (xcmd shows it, but doesn't keep it) |

Folders the plugin can't read add nothing and don't stop the count (the
complete answer then says `"partial":true`); a name that is gone or not a
folder answers zeros. The local plugin doesn't follow
links (a link counts as a file of no bytes) and sends the total so far at
most ten times a second. Cancelled, it ends with the `cancelled` error.

**Subfolders.** A plugin that announced `size_subfolders` also takes
`"subfolders":true`: then, while adding up the named folders, it reports
the totals of the folders below them, which xcmd keeps in its folder size
cache (so entering one of them shows its folders' sizes at once):

```json
{"id":12,"op":"size","path":"C:\\Users\\me","names":["Documents"],"subfolders":true,"max_depth":2,"min_bytes":1048576,"max_reported":20000}
{"id":12,"type":"subsize","path":"C:\\Users\\me\\Documents\\Taxes\\2025","bytes":3145728,"files":12,"folders":0}
{"id":12,"type":"subsize","path":"C:\\Users\\me\\Documents\\Taxes","bytes":9437184,"files":40,"folders":3}
{"id":12,"type":"size","name":"Documents","bytes":104857600,"files":2410,"folders":170,"complete":true}
```

| member       | meaning                                                     |
|--------------|-------------------------------------------------------------|
| subfolders   | `true`: report subfolders' totals (default `false`)         |
| max_depth    | Every folder down to this many levels below a named folder is reported (1: those directly in it; default 2) |
| min_bytes    | Deeper ones only if they hold at least this many bytes (default 1048576) |
| max_reported | At most this many `subsize` answers per request (default 20000) |

A `subsize` gives a subfolder's full `path` and the same `bytes`, `files`
and `folders` as `size`, once the whole of it was read; a subfolder with
something it couldn't read isn't reported. They come deepest first, before
the `size` of their named folder. Plugins that don't know `subfolders`
ignore it.

### `rows_open` — a folder's rows, as a table

Only if the plugin announced `rows`. F3 on a folder listed in a folder of
a layout with `"rows":true` (a table in a database) opens a grid, which
sends `rows_open`. Like `shell_open` it stays active, until the grid closes
(`cancel`); `rows_fetch` and `cell` name it as their `target`.

```json
{"id":50,"op":"rows_open","path":"/prod/Sales/Tables/dbo.Customers","sort":[{"column":"Name","desc":true}]}
{"id":50,"type":"schema","columns":[
   {"name":"Id","kind":"number","sql":"int","key":true},
   {"name":"Notes","kind":"text","sql":"nvarchar(max)","null":true},
   {"name":"Photo","kind":"binary","sql":"varbinary(max)","null":true,"sortable":false}],
 "rows_estimate":1250000,"cells":true,"note":"Dirty read"}
{"id":50,"type":"rows_status","read":10103,"complete":false}
{"id":51,"op":"rows_fetch","target":50,"offset":100,"limit":200}
{"id":51,"type":"rows","offset":100,"rows":[[100,"note",null],[101,{"cut":"long…","len":48213},null]]}
{"id":51,"type":"done"}
{"id":52,"op":"rows_fetch","target":50,"offset":0,"limit":0,"to_end":true}
{"id":53,"op":"cell","target":50,"row":101,"column":"Notes"}
{"id":53,"type":"cell","text":"the whole value…"}
{"id":53,"type":"done"}
{"id":54,"op":"cancel","target":50}
```

* `sort` (optional): the columns to sort by, in order; without it the rows
  come as the source has them. A column the source can't sort by is
  refused (`invalid_value`).
* `schema` comes first: the columns, each with `kind` (how its values
  look: `number`, right-aligned; `text`; `bool`; `date`; `binary`, as
  hex text), `sql` (its type as the source writes it), and `null`, `key`
  (part of what identifies rows) and `sortable` (default `true`).
  `rows_estimate`: about how many rows there are; `cells`: full values can
  be read with `cell`; `note`: shown with the rows (`Dirty read` when the
  source reads uncommitted data).
* `rows_status`, whenever it changes (at most ten times a second while
  reading): `read`, the rows read so far; `complete`, all of them;
  `sorting`, the source is still sorting before the first row; `reopened`,
  the source was read again after it had been closed while idle.
* `rows_fetch` answers with the rows `offset`… (at most `limit`) once they
  are read, as `rows` then `done`; fewer at the end. With `to_end` it first
  waits for all of them (limit 0: only `done`). A `cancel` of the fetch
  stops waiting.
* Values are `null`, numbers, strings, `true`/`false`, or a long value cut
  short, `{"cut":"…","len":48213}` (`len`: its full size in bytes).
* `cell` answers with a whole value, `{"type":"cell","text":"…"}`
  (`"binary":true`: hex text; `"cut":true`: cut at the plugin's limit),
  then `done`.

The SQL Server plugin reads a table with one query, on a connection of its
own, without shared locks where the database allows. It keeps the rows it
read in a spool file, reads at most 10,000 rows past the last one asked for
and then lets the query wait, and closes a query asked nothing for 10
minutes (it is run again, skipping the rows read, when more are asked).

### `read` — read a remote file

Plugins advertising `read` support the internal viewer. First request metadata:

```json
{"id":20,"op":"read","path":"/bucket/file","offset":0,"length":0}
{"id":20,"type":"data","size":12,"revision":"\"etag\"","data":""}
{"id":20,"type":"done"}
```

For bytes, send a nonzero `length` (at most 1 MiB), `offset` and the opaque
`revision` returned by the metadata request. The range must fit within
`size`. The plugin may send `progress` while preparing the read, then returns
exactly one `data` response followed by `done`, or an `error`. `data` contains
the complete requested bytes as standard
base64, along with the same `size` and `revision`. A changed file must
produce an error instead of returning bytes from a different revision.
`length:0` is reserved for metadata and requires offset zero and no revision.
Requests may be cancelled with `cancel`. Progress indicates the request is
still being prepared, even if its byte count has not changed.

### `write` — staged conditional file write

Plugins advertising `write` use one ID for the entire transaction:

```json
{"id":30,"op":"write_begin","path":"/bucket/file","size":3,"revision":"\"etag\""}
{"id":30,"type":"write_ready","offset":0}
{"id":30,"op":"write_chunk","offset":0,"data":"YWJj"}
{"id":30,"type":"write_ready","offset":3}
{"id":30,"op":"write_commit"}
{"id":30,"type":"done"}
```

The `write_begin` and each `write_chunk` receive a `write_ready` response
containing the next offset; wait for it before sending the next message.
`done` or `error` ends the transaction; unrelated requests must not use that
ID until it has ended. The nonempty `revision` must be the value from `read`; omit it to
create a file only if no file exists at that path. Chunks contain nonempty
standard base64, decode to at most 1 MiB, and must be consecutive starting at
offset zero. Their total must equal `size`; an empty file needs no chunks.
Plugins advertising `mtime` also accept `"mtime"` in `write_begin`: the
file's modification time in Unix seconds, applied as part of the commit
(see [`mtime`](#mtime--set-modification-times)). xcmd sends it only to
those plugins.
An incomplete commit fails and discards the transaction. An accepted
complete commit changes the destination only if the expected
revision still matches, or the destination is still absent for a creation.
A plugin whose server can't compare and replace in one step (SFTP) compares
immediately before it replaces.

xcmd's `write_commit` carries `"progress":true`: a plugin that uploads the
staged bytes only now may then answer with any number of `progress` responses
before the final one, a few times a second at most, with the `bytes` sent so
far and `total_bytes`. xcmd moves its progress bar by them, and waits as long
as they keep coming; without a word from the plugin it gives up after 30
minutes. Without the member, a plugin must not send them.

`{"id":30,"op":"write_abort"}` discards a transaction before commit and
ends it with `done`; it may be sent while waiting for `write_ready`. Staged
data is discarded when the plugin exits or the
transaction fails. Clients should abort
on errors and cancellation. A commit can have an **uncertain outcome** if the
connection fails while the destination is being changed: do not retry blindly;
inspect the destination. Cancelling a commit is best effort, and is not proof
that it did not take effect. Interrupted multipart S3 writes may also leave an
upload requiring cleanup.

### `write_compare` — replace only unchanged bytes

Plugins advertising `write_compare` accept `write_compare_begin` followed by
the same `write_chunk`, `write_commit`, and `write_abort` messages and
acknowledgments as `write`:

```json
{"id":30,"op":"write_compare_begin","path":"/file","expected_size":3,"size":3}
{"id":30,"type":"write_ready","offset":0}
{"id":30,"op":"write_chunk","offset":0,"data":"b2xkbmV3"}
{"id":30,"type":"write_ready","offset":6}
{"id":30,"op":"write_commit"}
{"id":30,"type":"done"}
```

The stream consists of exactly `expected_size` original bytes followed by
exactly `size` replacement bytes; offsets count across both. The destination
must already be a regular file. The plugin compares its complete contents
against the expected bytes and commits only if they match. On failure it
must preserve or restore the original, reporting its recovery location if
restoration fails. Cancellation and uncertain commit outcomes follow the
same rules as `write`. The local plugin implements this operation.

### `container_rewrite` — prepare an edited container

Providers advertising `container_rewrite` use `/` as their separator and
accept root-relative paths without a leading slash. They apply the changes
in order to the immutable mounted snapshot; no parent file is modified.
Changes use these forms:

* `{"op":"mkdir","path":"a/b","parents":true}` creates missing parents;
  `parents:false` creates only that directory.
* `{"op":"rename","from":"a","to":"b"}`, `{"op":"delete","path":"a"}`
  and `{"op":"copy","from":"a","to":"b"}` operate on entries or trees.
* `{"op":"add_file","path":"a","input":0}` adds an absent file.
* `{"op":"replace_file","path":"a","input":0,"expected":1}` replaces an
  existing file only if its complete decoded bytes match the expected input.
* `{"op":"set_meta","path":"a","mtime":1700000000,"mode":{"value":420},"hidden":true,"recurse":true}`
  changes what an existing entry keeps besides its bytes: any of `mtime`,
  `mode` (a mode change as in `set_props`, so `{"add":…,"remove":…}` keeps
  each entry's other bits) and `hidden`, applied to the entry's own values;
  with `recurse`, to everything inside a folder too. A folder that exists
  only because of its contents becomes a real one. Only providers that
  announce `container_meta` in `ops` take it; a provider stores what its
  format can.

`add_file` and `mkdir` may also say what the new entry keeps of its source:
`mtime` (Unix seconds, negative before 1970), `mode` (Unix permission bits)
and `"hidden":true`. A provider stores what its format can, and uses its own
defaults (the time of writing, its usual permissions) for what is absent:

```json
{"op":"add_file","path":"docs/a.txt","input":0,"mtime":1700000000,"mode":420}
```

`container_begin` may carry `options`: `level`, one of `store`, `fast`,
`normal` and `best`, which the provider maps to its own method and
settings, and `comment`, for formats with an archive comment. A level the
provider didn't announce in `create` is refused with `unsupported` before
anything is staged. Without a level the provider uses its default (the ZIP
provider deflates added and replaced files as at `normal`, and stores those
that don't get smaller).

```json
{"id":40,"op":"container_begin","changes":[…],"inputs":[3],"options":{"level":"best"}}
```

Destination collisions fail; a missing target or a stale expected input
fails the entire rewrite. `inputs` lists byte lengths in index order; the
client sends their concatenated contents through `write_chunk`, with a
`write_ready` acknowledgment after begin and each chunk, as for `write`.
Empty inputs need no chunks.

```json
{"id":40,"op":"container_begin","changes":[{"op":"add_file","path":"a","input":0}],"inputs":[3]}
{"id":40,"type":"write_ready","offset":0}
{"id":40,"op":"write_chunk","offset":0,"data":"YWJj"}
{"id":40,"type":"write_ready","offset":3}
{"id":40,"op":"container_commit"}
{"id":40,"type":"write_ready","offset":123}
{"id":41,"op":"container_read","target":40,"offset":0,"length":123}
{"id":41,"type":"data","size":123,"revision":"40","data":"..."}
{"id":41,"type":"done"}
{"id":40,"op":"container_abort"}
{"id":40,"type":"done"}
```

After `container_commit`, `write_ready.offset` is the output size. The client
reads the entire output with separate `container_read` request IDs, each with
a nonzero length of at most 1 MiB and a range inside that size. The response
uses the transaction ID as `revision` and returns exactly the requested bytes.
The output remains available until `container_abort`, which releases the
transaction even after a successful read. Aborting a rewrite in progress
cancels it and responds only after its work stops. `cancel` also discards
staging and ends the transaction with `cancelled`. Errors discard the
transaction, and staged data is private to the provider.

### `remove_if_revision` — conditional source removal

Plugins advertising `remove_if_revision` accept both of these requests:

```json
{"id":31,"op":"remove_if_revision","path":"/bucket/file","revision":"\"etag\""}
{"id":32,"op":"remove_empty_dir","path":"/bucket/folder"}
```

The first removes a file only if its revision from `read` still matches (a
plugin whose server can't do both in one step compares immediately before).
The second removes only an empty folder; it must never remove children or
discard data stored in a folder marker. Both return `done` or `error`.
An interrupted request can have an uncertain outcome and must not be blindly
retried as an unconditional deletion.

### `mtime` — set modification times

Plugins advertising `mtime` keep the modification time xcmd gives them:

```json
{"id":30,"op":"write_begin","path":"/srv/a.txt","size":3,"mtime":1700000000}
{"id":33,"op":"set_mtime","path":"/srv/dir","mtime":1700000000}
```

Times are Unix seconds (`mtime` may be negative for dates before 1970).
In `write_begin` the time is applied to the file once its bytes are
committed, before `done`. `set_mtime` changes an existing item, file or
folder, and returns `done` or `error`; xcmd uses it for folders after
everything in them has been written, since writing into a folder changes
its time. A plugin whose storage keeps a coarser time, or cannot represent
the value, stores the nearest it can. In `write_begin` the time is best
effort: if the storage refuses it, the commit still succeeds, since the
bytes are what matters. `set_mtime` reports a failure with `error`; xcmd
does not fail a copy because of it.

### Properties: `props`, `set_props` and `principals`

xcmd's Properties window (Alt+Enter) shows what a plugin knows about items
beyond its columns (attributes, permissions, owners, times, S3 headers…)
and changes what it allows. As with columns, **the plugin declares which
properties exist**, in `hello`, so the window can be laid out before any
value arrives and a mixed selection can be compared property by property:

```json
"props":[
  {"key":"mode","label":"Permissions","type":"mode","group":"permissions","edit":true,"recurse":true},
  {"key":"owner","label":"Owner","type":"principal","group":"permissions","edit":true,"recurse":true},
  {"key":"readonly","label":"Read-only","type":"flag","group":"attributes","edit":true,"recurse":true,"kinds":["f"]},
  {"key":"modified","label":"Modified","type":"datetime","group":"times","edit":true},
  {"key":"storage_class","label":"Storage class","type":"choice","group":"s3","edit":true,"recurse":true,
   "choices":[{"key":"STANDARD","label":"Standard"},{"key":"GLACIER","label":"Glacier"}],
   "confirm":"Each object is copied onto itself…"},
  {"key":"target","label":"Link target","type":"text"}]
```

| member  | meaning | default |
|---------|---------|---------|
| key     | Identifier (required); same rules as column keys | |
| label   | Shown name | key |
| type    | see below | `text` |
| group   | The tab it goes on: `general`, `attributes`, `permissions`, `times`, or any other word | `general` |
| edit    | Can be changed with `set_props` | false |
| recurse | Can be applied to everything inside folders | false |
| kinds   | `["f"]` or `["d"]`: only files, or only folders, have it | both |
| choices | For `choice`: the values, each with a label | |
| hint    | One line shown under the field | none |
| confirm | Changing it can't be undone or costs a request per item: xcmd always asks first, with this text and the item count, and offers no undo | none |

| type        | value | shown and edited as |
|-------------|-------|---------------------|
| `text`      | string | a field (multi-line text is shown read-only) |
| `number`    | number | a field |
| `size`      | bytes | "1.2 MB (1 234 567 bytes)" |
| `datetime`  | seconds since the Unix epoch, may have a fraction | local date and time; *Now*; *each item's own* other date |
| `flag`      | bool | a checkbox, with a third state for a mixed selection |
| `choice`    | one of the `choices` keys | a drop-down |
| `mode`      | number: the 12 Unix permission bits | a grid, octal, `rwxr-xr-x`, or a change like `u+x,go-w` |
| `principal` | `{"id":"501","name":"me"}` (name optional) | a field with completion from `principals` |
| `map`       | object of string to string | entries to add and remove |

Unknown types are shown read-only as text. `ops` lists `props` if the
plugin answers `props`, `set_props` if it changes properties, and
`principals` if it can list users and groups.

#### `props` — the values of items

```json
{"id":50,"op":"props","path":"C:\\Home\\dev","names":["Cargo.toml","target"]}
```

Responses: any number of `props`, then `done`:

```json
{"id":50,"type":"props","items":[{"n":"Cargo.toml","v":{"readonly":false,"modified":1764200000.25,"owner":"DESKTOP\\me"}},
                                 {"n":"target","v":{"hidden":false}}]}
{"id":50,"type":"done"}
```

* A property missing from `v` doesn't apply to that item (no Read-only on
  a Windows folder); `null` means it applies but the value is unknown.
* An item that no longer exists is left out.
* Cheap values may come first and slow ones later: the plugin may send the
  same item again with more keys (the local plugin on Windows sends owners
  and the access list in a second pass; S3 sends tags after the headers).
  xcmd merges them.
* xcmd asks for at most 1,000 names at a time. `cancel` works as for
  `details`.

#### `set_props` — change them (a long operation)

```json
{"id":51,"op":"set_props","path":"/home/me/site","names":["public","index.html"],
 "set":{"mode":{"files":{"value":420},"dirs":{"value":493},"x_only":false},
        "group":{"id":"33"},
        "accessed":{"from":"modified"}},
 "recurse":true}
```

`set` holds only what the user changed, by property key:

| change | for | meaning |
|--------|-----|---------|
| a value (`true`, `"text/html"`, `1764200000`, `{"id":"33"}`) | flags, text, numbers, choices, dates, principals | the new value. A principal may also be a name or a number as text, for the plugin to resolve (`invalid_value` if it can't) |
| `{"value":420}` | `mode` | set the mode exactly (`chmod 644`) |
| `{"add":64,"remove":2}` | `mode` | add and remove bits, keep the rest (`chmod u+x,o-w`) |
| `{"files":…,"dirs":…,"x_only":true}` | `mode` | one of the two above for files and one for folders; `x_only`: execute bits are added only to folders and to files that already have one (`chmod X`) |
| `{"put":{"env":"prod"},"remove":["old"]}` | `map` | entries to set and keys to remove; other entries stay |
| `{"from":"modified"}` | `datetime` | each item gets its own value of that other date |

Mixed selections keep what wasn't changed: a mode change with `add` and
`remove` touches only those bits of each item, and a map change only
those keys.

* `recurse`: also everything inside the named folders, depth first. Only
  properties declared with `recurse` are applied inside; the others only to
  the named items. **Links are never followed**: a link is changed itself
  where the system can (owner, times), and otherwise left alone.
* A folder is changed **after** its contents, so taking away write or
  execute permission from a folder can't lock the operation out halfway.
* The plugin checks the whole request before changing anything: an
  unknown or read-only property, or a value it can't use, ends it at once
  with `invalid_value`.
* Responses are the long-operation messages (below): `progress`, `ask`
  (kind `error`: `retry` or `skip`), and for each named item finished a
  `props` with its new values, then its `item`; finally `done`, `error` or
  `cancelled`.
* The local plugin runs it in its drive queue, like `delete`.

#### `principals` — users and groups to choose from

```json
{"id":53,"op":"principals","path":"/home/me/site","kind":"group","prefix":"ww"}
{"id":53,"type":"principals","items":[{"id":"33","name":"www-data"}]}
{"id":53,"type":"done"}
```

For completion in owner fields; `kind` is `user` or `group`. Without it,
the field takes a name or a number as typed.

#### What the plugins here declare

* **Local, Windows:** Read-only (files), Hidden, System, Archive, Not
  content indexed (editable, recursive); Compressed, Encrypted, Sparse,
  Offline, Reparse point (shown); Created, Modified, Accessed (editable);
  owner, file ID, hard links, link target, and a summary of the access
  list (shown; xcmd opens Windows' own Properties window, whose
  Security tab changes it).
* **Local, Linux and macOS:** mode, owner and group (editable, recursive;
  with `principals`), Modified and Accessed (editable), Status changed and
  Created (shown), inode, device, hard links, link target; on macOS also
  Hidden and Locked.
* **SFTP:** mode, owner and group by number (SFTP can't look names up),
  Modified and Accessed. Links are skipped: SFTP would change what they
  point to.
* **Saved connections** (SFTP, FTP, WebDAV, SMB, the cloud drives, SQL Server,
  MariaDB / MySQL): their settings, in a group `connection`, for the items of
  the plugin's top level only.
* **S3:** storage class, the content headers and user metadata (changed by
  copying each object onto itself, guarded by its ETag on both ends, so
  they have `confirm`), tags (changed in place), and ETag, version and
  encryption (shown). Objects over 5 GB are copied onto themselves in
  parts, guarded the same way.
* **Archives:** the providers answer `props` with each entry's Modified,
  and Permissions and Hidden where the format stores them. ZIP, 7z and TAR
  (also inside gz, xz…) announce `container_meta`: xcmd changes them with a
  `set_meta` rewrite of the archive, written back like any other edit. RAR
  entries, and the one file of a plain gz or xz stream, are shown only.

### `cancel` — stop a running request

```json
{"id":10,"op":"cancel","target":7}
```

Has no response of its own. The cancelled request should end soon with
`{"id":7,"type":"error","code":"cancelled","message":"Cancelled"}` (or `done`
if it had already finished). xcmd sends this when the user leaves a folder that is still loading.

### `mkdir` — create a folder

```json
{"id":11,"op":"mkdir","path":"C:\\Projects","name":"src/util"}
```

Creates folder `name` in folder `path`. `name` may hold several levels,
separated by the plugin's separator or `/`; missing levels are created, and
empty parts are ignored (`a//b/` is `a`, `b`). Each level must pass the name
rules.

Responses: the new item (the first level, if there are several) as one
`items` message, so xcmd can show it without re-reading the folder, then
`done` with `name`, the item to put the cursor on:

```json
{"id":11,"type":"items","items":[{"n":"src","k":"d","v":[null,1731700000]}]}
{"id":11,"type":"done","parent":null,"name":"src"}
```

If the whole path already exists the answer is an `exists` error. (xcmd then
puts the cursor on that folder.) A file in the way of a level is `exists`
too.

### `link` — create a symbolic or hard link

```json
{"id":14,"op":"link","path":"/home/me/bin","name":"tool","target":"/opt/tool/tool"}
{"id":15,"op":"link","path":"C:\\Backup","name":"notes.txt","target":"C:\\Projects\\notes.txt","hard":true}
```

Only if the plugin announced `symlink` (symbolic links) or `hardlink`
(`"hard":true`). Creates in folder `path` a link named `name` (one name,
checked against the name rules) to `target`. A symbolic link stores
`target` as given; a relative one is relative to `path`, and it may point to
nothing (yet). A hard link's `target` (also possibly relative to `path`)
must be an existing file. It **never replaces** an existing item.
Responses as for `mkdir`: the new item as `items` (with `"l":true` for a
symbolic link), then `done` with its `name`.

Errors: `exists` (the name is taken), `invalid_name`, `not_found` (`path`,
or a hard link's target, is gone), `invalid_path` (a hard link to a folder,
or across drives), and `not_permitted` when the system refuses (the local
plugin on Windows without Developer Mode or administrator rights).

xcmd's *Create symbolic link* (`Ctrl+Shift+F5`) and *Create hard link*
send the full path of the item under the cursor as `target`, and as `path`
the other panel's folder if it shows a folder of the same plugin, else the
item's own folder. `exists` and `invalid_name` keep the dialog open to
change the name; other errors close it.

### Plugin-owned interactive shells

Announce `"shell"` in the `hello` response's `ops`. During each `list`,
after `location`, send a shell selection for that normalized path:

```json
{"id":1,"type":"shell_context","path":"/server/docs","key":"opaque-connection-key"}
{"id":2,"type":"shell_context","path":"/"}
```

The opaque key is scoped to the plugin instance and selects a retained
terminal; omitting it (or setting it to `null`) disables the terminal at that
location. The plugin controls how locations share a shell, and should change
the key when connection configuration changes. Older plugins without this
capability keep their existing behavior.

```json
{"id":80,"op":"shell_open","path":"/server/docs","cols":120,"rows":40}
{"id":80,"type":"shell_data","data":"JCA="}
{"id":80,"type":"shell_cwd","path":"/server/docs"}
{"id":80,"op":"shell_input","data":"bHMN"}
{"id":80,"op":"shell_resize","cols":100,"rows":30}
{"id":80,"op":"shell_cd","path":"/server/src"}
{"id":81,"op":"cancel","target":80}
```

`shell_open` stays active until `done` or `error`. Input, resize, and directory
controls reuse that shell's id, with no separate acknowledgment; failures end
the shell with `error`. Dimensions are positive 16-bit integers. Input and
output are base64-encoded byte chunks of at most 8192 decoded bytes.
`shell_cwd` reports a ready prompt and its current directory in the plugin's
path syntax, allowing xcmd to navigate the active pane. xcmd sends `shell_cd`
only at a ready prompt with no unfinished input, and waits for the next
directory report before considering the change complete.

The plugin owns authentication, connection selection, PTY creation, and
directory translation. Cancellation closes only the shell, not other work
using its connection. xcmd uses the same terminal renderer and shortcuts as
for local shells.

### `rename` — rename an item in its folder

```json
{"id":12,"op":"rename","path":"C:\\Projects","name":"readme.txt","to":"README.txt"}
```

Renames `name` to `to` within `path`. It **never replaces** an existing
item: if `to` is taken, the answer is an `exists` error. A change of letter
case only must work on a case-insensitive file system too. Responses as for
`mkdir`: the item under its new name as `items`, then `done` with
`"name":"README.txt"`. Renaming to the same name succeeds without doing
anything.

### `renames` — rename many items of a folder

```json
{"id":40,"op":"renames","path":"C:\\Photos","steps":[
  {"name":"IMG_0001.jpg","to":"0001.jpg"},
  {"name":"b.txt","to":".b.txt.xcmd-mr-7f3a19c2"},
  {"name":"a.txt","to":"b.txt"},
  {"name":".b.txt.xcmd-mr-7f3a19c2","to":"a.txt"}]}
```

Only if the plugin announced `renames`. Renames items of folder `path`, one
step after another, **in the order given**: xcmd has already ordered them
so that no step needs to replace an item, and sends cycles (`a`→`b`,
`b`→`a`) through a temporary name. Each step works as `rename` does: it
never replaces an item, and a change of letter case only works on a
case-insensitive file system.

A **long operation** (see below): `progress` with steps as items, an `item`
for each step done, with `"to"` (`{"type":"item","name":"a.txt","to":"b.txt"}`),
`ask` for a step that can't be done (kind `error`, choices `retry` and
`skip`; a taken name is such an error too), and finally `done` (or `error`,
`cancelled`). The `item`s received are exactly what was done.

A skipped step skips, without asking, the later steps that needed it: those
whose `to` is the skipped step's `name` (it is still taken), and those whose
`name` is its `to` (that item never arrived). A plugin that can do all the
steps at once (rewriting an archive, say) may: then it asks nothing, sends
the `item`s at the end, and on failure ends with `error` having changed
nothing.

The local plugin runs `renames` in its queue for the drive, like `delete`,
`copy` and `move`. Without `renames`, xcmd sends a `rename` for each step.

### `delete` — delete items, or move them to the trash

```json
{"id":20,"op":"delete","path":"C:\\Projects","names":["old","notes.txt"],"trash":false}
```

Deletes the `names` in folder `path`, folders with everything in them, or
with `"trash":true` moves them to the system's trash (only if the plugin
announced `trash`). This is a **long operation** (see below): it reports
`progress`, sends an `item` for each of the `names` once it is gone, may
`ask` questions, and ends with `done` (or `error`, `cancelled` if stopped).

Deleting **never follows symbolic links or junctions**: a link is removed,
never what it points to. Before deleting permanently the local plugin counts
what it will delete, so the progress has totals; while counting, `total` is
`null` and `done` is the number found so far. Moving to the trash counts the
`names` only.

The local plugin asks about:

| kind       | when                                              | choices |
|------------|---------------------------------------------------|---------|
| `readonly` | a read-only file is about to be deleted           | `delete`, `skip` |
| `error`    | an item can't be deleted (in use, access denied…)  | `retry`, `skip` |
| `no_trash` | the item's drive has no trash (network, removable) | `delete` (permanently), `skip` |

A skipped item stays, and so do the folders it is in.

### `copy` and `move` — copy or move items to another folder

```json
{"id":30,"op":"copy","path":"C:\\Projects","names":["docs","notes.txt"],"dst":"D:\\Backup"}
{"id":31,"op":"move","path":"C:\\Projects","names":["notes.txt"],"dst":"..\\Archive","as":"notes-2026.txt"}
```

Copies (or moves) the `names` of folder `path` into folder `dst`, folders
with everything in them. `dst` may be relative to `path` and must exist.
`as`, only with a single name, is the name the item gets there. A **long
operation** like `delete`: `progress` (with bytes), an `item` for each of
the `names` once it is completely done, `ask` for decisions, and finally
`done` with `"path"` set to `dst` as normalized (or `error`). The `item`
carries `"to"` when the item got another name at the destination:

```json
{"id":30,"type":"item","name":"notes.txt","to":"notes (2).txt"}
```

A request that can't start at all ends with an error right away, before any
`progress`: `not_found` (no such destination), `invalid_path` (e.g. a folder
into itself), `invalid_name` (a bad `as`).

How the local plugin does it:

* A folder is never copied or moved into itself (links and letter case
  resolved). Everything is counted first, so progress has totals.
* A file is copied to a hidden temporary name (`.name.xcmd-part`) next to
  its target and renamed into place when complete: an existing file is only
  replaced by a complete copy, and a stopped copy leaves nothing behind.
  Progress moves and `cancel` works inside large files. Modification times,
  permissions, attributes, streams (Windows) and extended attributes (macOS)
  are kept; a folder made by the copy gets its times, permissions and
  attributes once it is filled. Symbolic links are copied as links.
* Operations on the same drive queue up (see below).
* `move` renames where it can (same file system). Across file systems each
  item is copied, then deleted once all of it was copied; progress counts the
  copying.
* Copying an item into its own folder keeps both without asking
  (`report (2).pdf`, `docs (2)`). Moving an item onto itself does nothing.
* A folder onto an existing folder merges into it; a file and a folder of
  the same name can only be kept both or skipped.

| kind     | when                                        | choices |
|----------|---------------------------------------------|---------|
| `exists` | the target name is taken                    | `overwrite`, `overwrite_older`, `skip`; a file and a folder: `keep_both`, `skip` |
| `error`  | an item can't be read, written or linked    | `retry`, `skip` |
| `encrypted` | an encrypted file can't stay encrypted at the destination (Windows) | `decrypt`, `skip` |

An `exists` question describes both items, so they can be compared:

```json
{"id":30,"type":"ask","q":2,"kind":"exists","name":"notes.txt",
 "message":"“notes.txt” already exists in the destination.",
 "choices":[…],"all":true,
 "src":{"k":"f","size":1200,"modified":1767225600},
 "dst":{"k":"f","size":800,"modified":1735689600}}
```

`k` is `d` for a folder, `f` otherwise; `size` and `modified` (Unix seconds)
are optional. "Overwrite if older" replaces the existing item only if its
modification time is earlier, and skips it otherwise.

### Long operations: `progress`, `item`, `ask` and `answer`

The local plugin runs `delete`, `copy` and `move` that touch the same drive
one after another, in the order they arrived; operations on different
drives run side by side. (A drive is a file system on Unix, a drive letter
or network share on Windows.) While one waits it sends `progress` with
`waiting`; a `cancel` ends the wait.

Operations that can take a while answer with any number of these before
their final `done` or `error`:

```json
{"id":20,"type":"progress","done":12,"total":340,"bytes":4096,"total_bytes":9000000,"current":"old\\a.txt","skipped":0}
{"id":20,"type":"item","name":"notes.txt"}
{"id":20,"type":"ask","q":1,"kind":"readonly","name":"old\\b.txt",
 "message":"“b.txt” is read-only. Delete it anyway?",
 "choices":[{"key":"delete","label":"Delete"},{"key":"skip","label":"Skip"}],"all":true}
```

* `progress`: items (files and folders) and bytes done so far; `total` and
  `total_bytes` are `null` while unknown; `current` is the item being worked
  on, relative to the request's folder. Send it a few times a second at most.
  `waiting` (optional) says the operation has not started yet because others
  go first, and names what they share (e.g. `"C:\\"`); a later `progress`
  without it means the wait is over.
* `item`: one of the request's `names` is finished, so xcmd can update the
  panels at once (`to`: its new name, if it got one).
* `ask`: the operation **waits** for an answer. `q` numbers the questions of
  this request; `message` is shown as is, and each choice becomes a button.
  Stopping is always possible (with `cancel`), so it is not a choice. With
  `"all":true` the user may answer for all later questions of the same kind.
  Unknown kinds are shown like any other. Enter takes `overwrite` in an
  `exists` question that offers it, and `skip` in every other question.

The answer:

```json
{"id":21,"op":"answer","target":20,"q":1,"choice":"skip","all":true}
```

`answer` has no response of its own. A `cancel` while a question is open
ends the request with `cancelled`.

### Forms

Any request, including `roots`, `list`, and `read`, may pause for a generic
form. The question number `q` is scoped to the original request:

```json
{"id":20,"type":"form","q":2,"title":"Connect","message":"Enter credentials",
 "fields":[{"key":"user","label":"User","value":"","required":true},
           {"key":"password","label":"Password","secret":true,"required":true}],
 "choices":[{"key":"connect","label":"Connect"}]}
{"id":21,"op":"form_answer","target":20,"q":2,"choice":"connect",
 "values":{"user":"alice","password":"..."}}
```

Fields and choices have unique, nonempty string keys and string labels.
`value` defaults to an empty string; `secret` and `required` default to
false. Secret fields are masked, not encrypted. Required fields must be
nonempty before a choice can be submitted. An empty `fields` array supports
confirmation questions; `choices` must contain at least one choice. Values
are strings keyed by field key; missing `values` means an empty object.
`form_answer` has no response of its own. Cancel closes the form and sends
`cancel` for its target; the original request eventually ends with `done` or
`error`. Plugins must not log secrets.

Settings most people leave alone can go in **sections**: lines that open and
close the fields under them, after the fields in no section. A field can also
have **suggestions** to pick from:

```json
{"id":20,"type":"form","q":1,"title":"New connection","message":"",
 "sections":[{"key":"ssh","label":"SSH tunnel","open":false,
              "summary":"{ssh_user}@{ssh_host}","empty":"none"}],
 "fields":[{"key":"server","label":"Server","required":true},
           {"key":"ssh_host","label":"Host","section":"ssh",
            "suggestions":[{"label":"alice@bastion.example.com",
                            "values":{"ssh_host":"bastion.example.com","ssh_user":"alice"}}]},
           {"key":"ssh_user","label":"Username","section":"ssh"}],
 "choices":[{"key":"save","label":"Save"}]}
```

| member | meaning |
|---|---|
| `sections[].key`, `label` | Unique, and what its line says |
| `sections[].open` | Shown open at first (default false). Open one that needs something corrected |
| `sections[].summary` | What is set there, on its line, kept up to date: text with field keys in braces |
| `sections[].empty` | Shown instead while a field `summary` names is empty |
| `fields[].section` | The section the field is in |
| `fields[].suggestions` | What can be picked. Picking one fills in the fields in its `values`; anything else can still be typed |

A field in a section can't be `required`, since it may be out of sight: check
it yourself and ask again. Summaries and suggestions can't name `secret`
fields. The answer has the values of all fields, those in closed sections too.

### Saved passwords (`unlock`)

Portable xcmd keeps saved passwords in its folder, encrypted with a key that
it derives from a master password only xcmd asks for. It tells its plugins
with `XCMD_SECRETS=file` (and `XCMD_CONFIG_DIR`, the folder): they then keep
passwords with `xcmd_core::secrets` (the Rust kit's `credentials::Secret`
does) instead of the system's keyring. A plugin that needs the key, to read
a password saved there or to save one, asks inside the request that needs
it:

```json
{"id":20,"type":"unlock","q":3}
{"id":21,"op":"unlock_answer","target":20,"q":3,"key":"<base64>"}
```

xcmd asks for the master password if it hasn't this session (or, at the
first save, for a new one, with *Don't save passwords* instead), and answers
with the key: 32 bytes, base64. Without `key` the user cancelled, or chose
not to save passwords: the plugin asks for the password as usual and
doesn't save it. `q` counts with the request's forms. `unlock_answer` has no
response of its own. A plugin asks only when it has a password saved there,
or is saving one; forgetting one needs no key. The key stays in memory, is
never logged, and isn't put in arguments or the environment.

## Errors

```json
{"id":7,"type":"error","code":"access_denied","message":"Access denied"}
```

`message` is shown to the user as is. An error ends the request. `code` is
optional and lets xcmd react to the kind of failure:

| code            | meaning                     | what xcmd does                                   |
|-----------------|-----------------------------|--------------------------------------------------|
| `cancelled`     | the client cancelled it     | nothing (shown nowhere)                          |
| `not_found`     | the path does not exist     | clears the list and drops the folder and its subfolders from the cache |
| `access_denied` | not allowed to read it      | shows the error, keeps cached rows visible       |
| `invalid_path`  | not a usable path           | clears the list, shows the error                 |
| `unsupported`   | unknown operation           | shows the error                                  |
| `exists`        | `mkdir`/`rename`/`link`: the name is taken | keeps the dialog open to change the name (`mkdir` of an existing folder: goes to it) |
| `invalid_name`  | the name breaks the plugin's rules | keeps the dialog open to change the name |
| `invalid_value` | `set_props`: a value or property the plugin refuses | shows the error in the Properties window; nothing was changed |
| `not_permitted` | `set_props`: the change needs rights the user doesn't have | shows the error |
| *(none/other)*  | anything else               | shows the error, keeps cached rows visible       |

## How xcmd uses the protocol

* Navigating shows the **cached** listing of the target folder immediately
  (dimmed), sends `list`, and merges incoming items into the visible list:
  known names are updated and confirmed, new names appear. On `done`, names
  not seen again are removed. The UI re-sorts at most ten times a second while
  loading.
* Leaving a folder that is still loading sends `cancel`; the partial result
  is kept in the cache (and labeled as partial when shown again).
* The user can also cancel any running `list` or `details` request from the
  background tasks popup in the status bar. xcmd stops routing its responses
  at once, so a plugin that finishes the request anyway does no harm.
* The cache is in memory only, keyed by (plugin, path), limited to 400
  folders and ~128 MB of rows, least recently used first out.
* After `mkdir` or `rename`, xcmd adds the item from the `items` answer (and
  removes the old name) in every tab showing that folder, then puts the
  cursor on it. If that folder is still being read, it is read again, since
  the read may have started before the change. After renaming a folder, its
  cached listing and those of its subfolders are dropped.
* Multi-rename (Ctrl+M) works out every new name first and shows it; only
  when nothing is wrong does it send `renames` (or, without it, one `rename`
  after another; in an archive, one rewrite). Each `item` renames the row in
  every tab showing the folder. The steps are written to `multi-rename.log`
  next to the settings as they are done, so the batch can be undone, also
  after a crash.
* `delete` runs in its own window, which first asks for confirmation, then
  shows `progress` and any `ask`, and closes when done. Each `item` removes
  that row from every tab showing the folder, and drops what is cached in and
  below it. Stopping (the window's Stop, Escape, its close button or the
  background tasks popup) sends `cancel`.
* `copy` and `move` run in the same kind of window, which first asks where
  to (and, for one item, under what name). An error before anything was done
  (`not_found`…) is shown in that form, to fix the destination. Each `item`
  of a `move` removes the row from the source folder; each `item` of a
  `copy` deselects it. When the request ends, however it ends, every tab
  showing the destination is read again, with the cursor on the item if
  there was only one.
* Copying or moving between two plugins (or a plugin and the local file
  system) lists the source with `list`, reads each file with `read` and
  writes it with `write`. Each file and folder keeps the source's `modified`
  time when the source lists one: local destinations are set directly, a
  destination plugin gets `mtime` in `write_begin` and `set_mtime` for
  folders, if it offers `mtime`. Without it, copies get the time of the copy.
* `Space` on a folder that it selects, and the *Calculate folder sizes*
  command (`Alt+Shift+Enter`: the selected folders, or all), send `size`.
  The totals so far show in the folder's Size column, marked as unfinished,
  and the last one stays; it sorts and counts in the selection's size like a
  file's. Leaving the folder or closing the tab sends `cancel`; the request
  is also listed among the background tasks. A folder the request didn't
  finish shows no size again.
* Opening the drive menu sends `roots` to every plugin that offers it. What a
  plugin answered last time is shown at once and replaced as the new
  answers arrive. The place the panel is in (the one whose path is the
  longest start of the panel's) is lit first, in its node, the only one
  expanded. Choosing one of a node's actions sends `root_action`; its forms
  show as any request's, and the place its `done` names is shown. F7 at a
  non-`local` plugin's top level sends its first action too, and then reads
  the list again with the new item under the cursor.
* Opening a file (`Enter`, double-click) or editing it (`F4`) sends nothing
  to a `local` plugin: xcmd hands the file's path to the system, which opens
  it with its default app, or to the editor. A file of another plugin is
  first copied to a temporary file with `read` (metadata, then the bytes at
  that revision), which is opened instead; a plugin without `read` can't
  have its files opened. When the copy is saved and its bytes differ from
  what was read, xcmd writes it back with `write`, giving the revision it
  read (or got after its last write), so a file changed meanwhile is not
  replaced and the plugin answers with an error. After a write, xcmd reads
  the file again to check it and to learn its new revision. A plugin
  without `write` gets nothing back: its copies can't be saved. An entry of
  a ZIP archive is written back as an edit of the archive, only if the
  entry still holds the bytes that were read.
* Editing a new file (`Shift+F4`) in a folder of a plugin that can `write`
  first sends a `write` of zero bytes with no revision, which creates the
  file only if there is none (`exists` is fine: that file is edited), then
  reads and edits it as above.
* After rows are drawn, xcmd sends `details` for visible files that match a
  lazy column's `exts`, and visible folders if a lazy column has `folders`,
  that have no value yet. Values stay cached with the row
  until its inline values change.
* When a panel is sorted by a lazy column, xcmd requests that column for every
  matching file, not just visible ones: on-screen rows first, then the rest in
  batches of 64 with at most two requests in flight. The view re-sorts as
  values arrive (at most ten times a second); rows without a value yet sort
  as missing (first when ascending).
