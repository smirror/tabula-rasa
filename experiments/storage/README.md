# Storage comparison tools

This standalone Cargo workspace compares storage strategies on synthetic data. It is **not** the Tabula Rasa CLI, a migration utility, or a way to open a user repository. For the behavior of the application, see the [user guide](../../docs/usage.md) and [performance guide](../../docs/performance.md) (Japanese).

## Run a small check

Run from this directory with a Rust toolchain and a native compiler. Use a disposable workspace with free space for temporary stores. The workspace has its own lockfile and target directory.

```sh
cargo test --locked
cargo run --locked -- --smoke
```

See the [command dispatcher](src/main.rs) for available workloads and [Cargo.toml](Cargo.toml) for optional native dependencies. The full matrix is a load test, not a prerequisite for using the product. Different sync settings, concurrent writers sharing a database, and writers with independent stores are different workloads.

## Where results belong

Use a GitHub issue for each investigation. Include the revision, environment, data shape, durability settings, run order, stopping criteria and failed runs. Keep raw stores and credentials out of Git and Issues.

[Archived methods and reports](https://github.com/smirror/tabula-rasa/issues/28) · [Selection criteria](https://github.com/smirror/tabula-rasa/issues/28#issuecomment-8211249433) · [Decision and recovery tests](https://github.com/smirror/tabula-rasa/issues/28#issuecomment-8211249710)
