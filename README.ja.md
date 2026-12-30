# Tabula Rasa

[English](README.md) · [使い方](docs/usage.md) · [仕組みと設計理由](docs/architecture.md) · [共有先の運用](docs/operations.md) · [性能と限界](docs/performance.md)

Tabula Rasa は、大きなリポジトリの一部を編集するための実験的なバージョン管理システムです。**版はツリー全体を表しますが、作業に必要なファイルだけを手元に置けます。** 例えば、2ファイルだけを取得してオフラインで編集・記録し、残りをダウンロードせずに変更を共有先へ戻せます。

記録で進むのは自分の作業先端で、共有先の `main` ではありません。共有先は競合への回答を待つ間も独立した提出をまとめ、候補を検証してから採用します。記録や採用で、誰かの作業ファイルが勝手に書き換わることはありません。

macOS・Linux 向けの試作で、Git 互換ではありません。試験用データでお試しください。**`--db` は SQLite ファイルではなく RocksDB のディレクトリを指定します。** 旧 SQLite v2 を使っている場合は[オフライン移行と切り戻し](docs/migrate-v2.md)を参照してください。自動変換はしません。作業ディレクトリや交換用の bundle だけでは、管理共有先を丸ごと復旧できません。

## 2ファイルを確認して、片方だけ記録する

Rust stable、Cargo、RocksDB と AWS-LC のビルドに使う C/C++ 開発環境、libclang、`jq` を用意します。libclang が自動検出されない場合は `LIBCLANG_PATH` にそのディレクトリを指定してください。リポジトリのルートから Bash で順に実行してください。例では新しい作業場所を作り、`pwd` で場所を表示します。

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
repo record checked.json edit save-1 'ガイドだけを記録' guide.md
head=$(repo tip work | jq -er .head)
repo work-status "$head" edit guide.md notes.md
mkdir saved
repo restore "$head" saved guide.md
cmp edit/guide.md saved/guide.md
```

`check` では両方を確認しましたが、`record` で記録したのは `guide.md` だけです。`notes.md` は手元の下書きとして残ります。`cmp` が何も表示せず正常終了すれば、復元したファイルは元の内容と同じです。

DB と確認票 `checked.json` は `edit/` の外に置きます。次の変更では再度 `check` し、新しい要求 ID を使います。応答を受け取れず**同じ要求を再送**する場合は、元の ID、引数、確認票、ファイルをそのまま使います。

作業端末専用なら `init --terminal`、将来共有先にする可能性があれば `init` を使ってください。端末専用 DB は、共有先が版を最初に受け取った相手を記録する台帳を持たないため、後から管理共有先にはできません。

## 目的別ガイド

| やりたいこと | 読む文書 |
|---|---|
| 一部だけ取得して編集し、転送中断から再開・レビュー・復元まで試す | [使い方](docs/usage.md) |
| ファイルの同一性、部分取得、記録の原子性、検証の失効を理解する | [仕組みと設計理由](docs/architecture.md) |
| 同じホストに管理共有先を作り、権限を分け、競合や障害に対処する | [共有先の運用](docs/operations.md) |
| 同期 WAL の復旧・旧形式の扱い・チェックポイントを確認する | [保存形式と保証](docs/rocksdb-format.md) |
| 過去の記録時間・転送量・採用までの待ち時間を調べる | [性能と測定範囲](docs/performance.md) |

**旧 SQLite 版**で独立した16個の DB の各4万ファイル中2件を変更した同一ホストの測定では、継続記録の p95 は試行別中央値で **6.42 ms** でした。これは旧版の記録 API の時間で、RocksDB 版の性能や CLI 起動・転送・共有先での採用時間を示すものではありません。各測定の条件や限界は[性能ガイド](docs/performance.md)にまとめています。

## 開発する場合

コマンドの引数は `"$trasa" --help` や `"$trasa" record --help` で確認できます。テストはリポジトリのルートで `cargo test --locked` を実行します。ネットワーク試験には OpenSSL CLI も必要です。

PR ごとの変更記録・試験計画・試行別データ・調査経緯は [GitHub Issues](https://github.com/smirror/tabula-rasa/issues/28) で管理します。製品文書には現行の使い方と仕組み、その設計を選んだ理由、性能と保証の限界を残します。

[Apache License 2.0](LICENSE)
