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

## P2：作業と統合を分ける

`branch a ID` / `branch b ID` で同じ基点から開始する。`view a dir-a x` と `view b dir-b x` は存在しないディレクトリに x だけを別々に展開する。出力の `pinned` は作成時点の版。その他の内容はストアを共有し、固定 ID の `restore` で明示的に追加する。単独作業は既存ディレクトリでもよいが、同じビューを同時に編集・更新しない。作業ディレクトリと task の対応は呼び出し側で管理し、取り込み後は新しいビューを作る。参照専用の透明なマウントではない。

1. `branch feature BASE_ID` → `propose feature A_ID` → `candidate CANDIDATE_ID`。先端はまだ動かない。共通祖先が一意なら fast-forward またはファイル単位の三者統合。複数の最良祖先や同一ファイルの競合は自動解決しない。統合時は履歴と必要な索引を列挙する。
2. `verify CANDIDATE_ID x dep -- /bin/sh -ec 'test -s x && test -s dep'` で指定した通常ファイルだけの一時入力から検査する。出力先は `$TABULA_OUT`。`proof PROOF_ID` で Snapshot・指定パス・コマンドを確認する。信頼するコマンド専用。シェルの sandbox ではなく、外部ライブラリや時刻の固定は利用者の責務。引数は保存されるので秘密を渡さない。
3. `adopt PROOF_ID REQUEST` で検証した対象の期待旧版・世代が一致するときだけ採用。B の統合、main への反映も `propose` から繰り返す。作業ファイルは書き換えない。

`cargo test --test views`：2接続で各4回の記録、別案の保存・置換・chmod・リンク拒否、競合、固定した依存と古い検証結果の拒否（A03〜A06・A11）。
