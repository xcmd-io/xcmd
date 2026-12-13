# tiberius-ng 0.13.2, patched

A copy of [tiberius-ng](https://github.com/MattJackson/tiberius-ng) 0.13.2
from crates.io, used in place of it through `[patch.crates-io]` in the
workspace's `Cargo.toml`. Its examples, tests and dev-dependencies are left
out.

The one change: `Client::batch`, which streams everything a batch sends
back as `BatchItem`s (result sets, rows, `PRINT` messages, every error with
its line, row counts, and changes of database and transaction), for the SQL
Server plugin's console. The released API hands over only result sets and
the first error. The patch adds `Client::batch` (client.rs), `BatchItem`,
`BatchStream` and `ServerMessage` (tds/stream/query.rs, exported in lib.rs)
and `TokenDone::has_count` (tds/codec/token/token_done.rs); nothing else
changed.

Once tiberius-ng releases an equivalent, drop this copy and the patch entry.
