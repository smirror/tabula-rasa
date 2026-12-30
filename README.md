# Tabula Rasa

[日本語](README.ja.md) · [User guide](docs/usage.md) · [How it works](docs/architecture.md) · [Hub operations](docs/operations.md) · [Performance](docs/performance.md)

Tabula Rasa is an experimental version control system for working on a few files in a large repository. **A version describes the whole tree, but you only need the paths you're editing.** You can fetch two files, edit and record them offline, then send your changes back without downloading the rest of the project.

Recording advances your local task, not the shared `main`. The hub can combine independent submissions while a conflict waits for its author. It verifies the candidate before publishing it. Neither recording nor publication rewrites anyone's working files.

This is a Unix prototype, not a Git-compatible client. Use disposable data. The CLI stores history in SQLite; a working directory or an exported bundle is not a backup of a managed hub.

## Try a selective recording

From the repository root, use stable Rust, Cargo, a native build toolchain for SQLite and AWS-LC, and `jq`. Run the example in Bash. It creates a fresh directory and prints its location.

```bash
cargo build --release --locked --bin tabula-rasa
trasa="$PWD/target/release/tabula-rasa"
demo=$(mktemp -d) && cd "$demo"
pwd
repo() { "$trasa" --db local.db "$@"; }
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
| Estimate recording time, transfer size and adoption latency | [Measured performance and limits](docs/performance.md) |

In a local benchmark with 16 independent databases and two edits per 40,000-file tree, the median per-run p95 for repeated recording was **6.42 ms**. This measures the recording API, not CLI startup, network transfer or adoption. The [performance guide](docs/performance.md) describes those boundaries and the separate hub workloads.

## Development

Run `cargo test --locked` from the repository root. Network tests also require the OpenSSL CLI. Keep PR narratives, test plans, trial data and investigations in [GitHub Issues](https://github.com/smirror/tabula-rasa/issues/28). Product documentation describes supported behavior, why it works that way and where its guarantees end.

[Apache License 2.0](LICENSE)
