# Tabula Rasa

[日本語](README.ja.md) · [User guide](docs/usage.md) · [How it works](docs/architecture.md) · [Hub operations](docs/operations.md) · [Performance](docs/performance.md)

Tabula Rasa is an experimental version control system for working on a few files in a large repository. **A version describes the whole tree, but you only need the paths you're editing.** You can fetch two files, edit and record them offline, then send your changes back without downloading the rest of the project.

Recording advances your local task, not the shared `main`. The hub can combine independent submissions while a conflict waits for its author. It verifies the candidate before publishing it. Neither recording nor publication rewrites anyone's working files.

This is a macOS and Linux prototype, not a Git-compatible client. Use disposable data. **`--db` now names a RocksDB directory, not a SQLite file.** For an existing SQLite v2 repository, follow the [offline migration and rollback guide](docs/migrate-v2.md). There is no automatic conversion. A working directory or an exported bundle is not a backup of a managed hub.

## Try a selective recording

Use stable Rust, Cargo, a C/C++ toolchain for RocksDB and AWS-LC, libclang and `jq`. If libclang is not detected, set `LIBCLANG_PATH` to its directory. Run the example in Bash from the repository root. It creates a fresh directory and prints its location.

```bash
cargo build --release --locked --bin tabula-rasa
trasa="$PWD/target/release/tabula-rasa"
demo=$(mktemp -d) && cd "$demo"
pwd
repo() { "$trasa" --db local.rocks "$@"; }
repo init --terminal
mkdir edit
printf 'Ready\n' > edit/guide.md
printf 'Draft\n' > edit/notes.md

repo check work edit guide.md notes.md > checked.json
repo record checked.json edit save-1 'Record only the guide' guide.md
head=$(repo tip work | jq -er .head)
repo work-status "$head" edit guide.md notes.md
mkdir saved
repo restore "$head" saved guide.md
cmp edit/guide.md saved/guide.md
```

`check` inspected both files. `record` saved only `guide.md`, so `notes.md` is still a local draft. `cmp` exits silently when the restored file matches. Keep the database and `checked.json` outside `edit/`. For another change, run `check` again and choose a new request ID. To retry the *same* request after a lost response, keep the original ID, arguments, receipt and files.

Use `init --terminal` for a work-only database. Use `init` for a store that may become a hub. A terminal cannot be promoted because it does not track who first delivered a version.

## Where to go next

The detailed guides are in Japanese. Run `"$trasa" --help` or `"$trasa" record --help` for the English command reference.

| Task | Guide |
|---|---|
| Fetch a subset, work offline, resume an interrupted transfer, review and restore | [Local workflow](docs/usage.md) |
| Understand file identity, partial trees, atomic recording and stale proofs | [Architecture and design decisions](docs/architecture.md) |
| Set up a loopback hub, assign permissions, resolve conflicts and recover safely | [Operator guide](docs/operations.md) |
| Withdraw, replace or revert a submission | [Cancellation guide](docs/p24-cancellation.md) |
| Materialize selected files, update them and recover interrupted updates (Japanese) | [Workspace guide](docs/p25-workspace.md) |
| Inspect retention, pin snapshots offline, restore independent backups, or reclaim expired terminal data (Japanese) | [Retention and recovery](docs/p26.md) |
| Understand synchronous WAL recovery, legacy stores and checkpoints | [Storage format and guarantees](docs/rocksdb-format.md) |
| Review historical recording, transfer and adoption measurements | [Measured performance and limits](docs/performance.md) |

In a local benchmark of the **previous SQLite version** with 16 independent databases and two edits per 40,000-file tree, the median per-run p95 for repeated recording was **6.42 ms**. This measures the old recording API, not RocksDB, CLI startup, network transfer or adoption. The [performance guide](docs/performance.md) describes those boundaries and the separate hub workloads.

## Development

Run `cargo test --locked` from the repository root. Network tests also require the OpenSSL CLI. Keep PR narratives, test plans, trial data and investigations in [GitHub Issues](https://github.com/smirror/tabula-rasa/issues/28). Product documentation describes supported behavior, why it works that way and where its guarantees end.

[Apache License 2.0](LICENSE)
