# Tabula Rasa

[Issue #1](https://github.com/smirror/tabula-rasa/issues/1) の実験的な部分実体化 VCS。作業先端ごとに変更を記録し、統合・検証・公開を別の操作にする。Git 互換の代替製品ではない。

- [操作契約と設計判断](docs/contracts.md)
- `cargo test`：選択記録、失敗時の全体状態、部分取得を含むテスト
- `cargo run --release --example baseline`：全件 map を複製する参照モデルの時間（永続化・I/O なし）

Rust stable を使用。P0 は参照モデルであり、実データを管理するコマンドではない。
