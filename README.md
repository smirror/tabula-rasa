# Tabula Rasa

[Issue #1](https://github.com/smirror/tabula-rasa/issues/1) の実験的な部分実体化 VCS。作業先端ごとに変更を記録し、統合・検証・公開を別の操作にする。Git 互換の代替製品ではない。

- [操作契約と設計判断](docs/contracts.md)
- `cargo test`：選択記録、失敗時の全体状態、部分取得を含むテスト
- `cargo run --release --example baseline`：全件 map を複製する参照モデルの時間（永続化・I/O なし）

Rust stable、Unix 用。実験用のデータだけで試してください。

## P1：明示確認とローカル記録

`cargo build` 後、空の実験ディレクトリで実行する（`trasa` は `target/debug/tabula-rasa` の絶対パス）。データベースと確認票は作業ディレクトリの外に置く。

```sh
mkdir w out
"$trasa" --db repo.db init
printf 'first\n' > w/a
printf 'later\n' > w/b
"$trasa" --db repo.db check work w a b > checked.json
"$trasa" --db repo.db record checked.json w op-1 'only a' a
"$trasa" --db repo.db tip work
```

出力 `head` を `ID` として `show ID`、`restore ID out a` で確認・復元する。以後も各コマンドに `--db repo.db` を付ける。`check work w --rename a:c` と `check work w --delete a` は履歴上の明示操作であり、元のファイルを消さない。確認票のパス外は未確認。`record` の末尾の選択省略は確認した変更の全部。同じ要求 ID を再送する場合、同じ確認票と引数を使う。成功時に作業ファイルを変更しない。次の記録は改めて確認する。

部分取得では別 DB を `init` し、`fetch-index SOURCE_DB ID` → `branch task ID` → `fetch-body SOURCE_DB ID a` → `restore ID out a`。索引は全件、内容だけが選択取得であり、他の未取得内容の復元や親履歴の参照には追加取得が必要。

`cargo test -- --nocapture`：A01/A02/A07 は N=4,000、K=2、重複する2 byte の変更で、確認と記録に索引62読取・12新規、ストアの内容2 byte 読取・2 byte 新規（初回計測、ファイル入力と DB の物理 I/O は含まない）。A09 はテスト子プロセスを保存中・先端更新直後・確定後応答前で終了し DB を開き直す。電源断・装置故障は試験対象外。
