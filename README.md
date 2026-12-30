# Tabula Rasa

[Issue #1](https://github.com/smirror/tabula-rasa/issues/1) の実験的な部分実体化 VCS。作業先端ごとに変更を記録し、統合・検証・公開を別の操作にする。Git 互換の代替製品ではない。

- [操作契約と設計判断](docs/contracts.md)・[受入結果、計測方法、制約](docs/acceptance.md)
- [仕様整理](docs/spec-2026-12-28.md)・[P5 並行提出](docs/p5.md)・[P6 増分比較と公開検査](docs/p6.md)・[P7 文書からの依存探索](docs/p7.md)
- [P8 差分同期・中断再開と作業開始から全体復元までのCLI例](docs/p8.md)
- [P9 部分レプリカのまま記録・提出・競合解消](docs/p9.md)・[性能判定と制約](docs/p9-results.md)
- [P10 大規模な完全転送・共有先の並行提出](docs/p10.md)
- [P11 ファイル履歴の部分取得・版間差分・作業ファイルの状態](docs/p11.md)
- [P12 検査キャッシュの回収](docs/p12.md)・[P13 相互認証付きネットワーク同期](docs/p13.md)
- [P14 ファイルIDと来歴](docs/p14.md)・[P15 独立端末の並列記録](docs/p15.md)・[P12〜15 統合検証](docs/p12-15-results.md)
- [P15.5 保存モデル比較](docs/p155-results.md)・[P16 先端更新後の再合成](docs/p16-reuse.md)・[常駐する共有先](docs/p16-service.md)
- [P17 遠隔の回答と修正](docs/p17-results.md)・[P18 権限と復旧](docs/p18-results.md)・[P19 全件決着と回帰](docs/p19-results.md)・[P15.5〜P19 最終照合](docs/p155-p19-final.md)
- 不足した版・索引・本文・書換え証拠を特定して再開する：[提出・比較・公開](docs/p19-resume.md)・[部分取得・ファイルID](docs/p19-read-resume.md)・[複数欠損](docs/p19-multi-gap.md)・[回答時と再利用時の補完](docs/p19-answer-gap.md)・[失敗した回答の修正と再合成の再開](docs/p19-recheck.md)・[オフライン記録の修正と管理証拠の復旧](docs/p19-offline-proof.md)・[修正前後の候補欠損](docs/p19-correction-gap.md)・[証拠失効・確定応答の再送と記録回帰](docs/p19-replay-proof.md)
- `cargo test`：選択記録、失敗時の全体状態、部分取得を含むテスト
- `cargo run --release --example baseline`：全件 map を複製する参照モデルの時間（永続化・I/O なし）

## 保存形式 v3（RocksDB）

Rust stable、macOS / Linux 用。ビルドには C/C++ コンパイラ、libclang、AWS-LC のビルド環境、ネットワーク統合試験には OpenSSL CLI が必要です。libclang が自動検出されない場合は `LIBCLANG_PATH` にそのディレクトリを指定してください。`cargo build --locked` でビルドできます。

`--db` は**単一ファイルではなくディレクトリ**です。新規なら未使用のパスに `init` します。旧 SQLite v2 を使っている場合は[非破壊の一括変換と切り戻し](docs/migrate-v2.md)を参照してください。自動変換や旧形式への書き戻しはしません。bundle は引き続き TABULA02 / TABULA03 です。実験用のデータだけで試してください。

新規ストア（`sync-wal`）の書込は RocksDB の WAL だけを同期して成功を返します。プロセス停止で WAL 末尾の分割レコードが未完でも、最後の完全なバッチまで復旧し、同じ要求を再送できます。外部からの切り詰めで成功応答済みの書込が失われた場合と区別できないことがあり、電源断や媒体故障に対する耐久性は保証しません。既存の `sync-floor` ストアは自動変換せず、同期済み番号の検査・更新を続けます。新形式への切替手順と保証の範囲は[保存形式・同期境界](docs/rocksdb-format.md)を参照してください。

[移行試験と検証範囲](docs/rocksdb-verification.md)も参照してください。起動中のDBの移動やファイル単位のコピーは避け、複製には `Repo::checkpoint` を使ってください。過去の仕様・計測資料、`tools/p*` と `experiments/storage/` の旧DB向け実験は当時の版での記録です。現行ストアに直接適用しないでください。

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

出力 `head` を `ID` として `show ID`、`restore ID out a` で確認・復元する。以後も各コマンドに `--db repo.db` を付ける。`check work w --rename a:c` と `check work w --delete a` は履歴上の明示操作であり、元のファイルを消さない。確認票のパス外は未確認。`record` の末尾の選択省略は確認した変更の全部。同じ要求 ID を再送する場合、同じ確認票と引数を使う。成功時に作業ファイルを変更しない。次の記録は改めて確認する。確認票は生成した DB 専用。作業開始時の `generation` が分かる場合は `check work w --at GENERATION a` とし、古いビューを拒否する。省略時は確認開始時の先端を使用する。

**作業端末専用**なら新しい場所で `init --terminal` を使えます。共有先が初回受領者を記録するための台帳を作らず、ローカル記録・部分取得・提出に使います。このDBを後から管理共有先にはできません。共有先には従来の `init` を使ってください。既存のDBの帰属情報を作者名や再送者から補うことはありません。

部分取得では別 DB を `init` または `init --terminal` で作成し、`fetch-index SOURCE_DB ID` → `branch task ID` → `fetch-body SOURCE_DB ID a` → `restore ID out a`。この場合、索引は全件、内容だけが選択取得。P4 の `fetch-paths SOURCE_DB ID a b` なら索引も対象経路だけを取得する。未取得の経路にある rename 先や、親履歴を扱うときは追加取得が必要。

`cargo test -- --nocapture`：A01/A02/A07 は N=4,000、K=2、重複する2 byte の変更で、確認と記録に索引62読取・12新規、ストアの内容2 byte 読取・2 byte 新規（初回計測、ファイル入力と DB の物理 I/O は含まない）。A09 はテスト子プロセスを保存中・先端更新直後・確定後応答前で終了し DB を開き直す。電源断・装置故障は試験対象外。

## P2：作業と統合を分ける

`branch a ID` / `branch b ID` で同じ基点から開始する。`view a dir-a x` と `view b dir-b x` は存在しないディレクトリに x だけを別々に展開する。出力の `pinned` は作成時点の版。その他の内容はストアを共有し、固定 ID の `restore` で明示的に追加する。単独作業は既存ディレクトリでもよいが、同じビューを同時に編集・更新しない。作業ディレクトリと task の対応は呼び出し側で管理し、取り込み後は新しいビューを作る。参照専用の透明なマウントではない。

1. `branch feature BASE_ID` → `propose feature A_ID` → `candidate CANDIDATE_ID`。先端はまだ動かない。実際の親をたどって一方が他方の祖先であれば、その子孫の版を選ぶ。それ以外は共通の基点を求めてファイル単位の三者統合を行う。複数の最良祖先や同一ファイルの競合は自動解決しない。rename は両側で明示した元・先と最終内容が一致するか、他方が両端を変更していない場合だけ自動統合する。移動と削除、異なる移動先、三者比較に必要な履歴の不足では候補を作らない。統合時は履歴と必要な索引を列挙する。
2. `verify CANDIDATE_ID x dep -- /bin/sh -ec 'test -s x && test -s dep'` で指定した通常ファイルだけの一時入力から検査する。`--absent x` は索引上の不在を要求し、未取得を不在とみなさない。最後のファイルを削除した空の版だけは `verify CANDIDATE_ID -- /bin/sh -ec 'test ! -e x'` のようにパスなしでも検証できる。出力先は `$TABULA_OUT`。`proof PROOF_ID` で Snapshot・指定パス・不在指定・コマンドを確認する。信頼するコマンド専用。シェルの sandbox ではなく、外部ライブラリや時刻の固定は利用者の責務。引数は保存されるので秘密を渡さない。
3. `adopt PROOF_ID REQUEST` で検証した対象の期待旧版・世代が一致するときだけ採用。B の統合、main への反映も `propose` から繰り返す。作業ファイルは書き換えない。

`cargo test --test views`：2接続で各4回の記録、別案の保存・置換・chmod・リンク拒否、競合、固定した依存と古い検証結果の拒否（A03〜A06・A11）。

## P3：履歴編集と独立したストア間の交換

`tip work` の `head` と `generation` を指定して `rewrite work HEAD GENERATION REQUEST` の後に次の操作を付ける。対象は親が一つの作業先端に限定する。過去の版なら `branch` で別案を作る。操作 ID はストア内で再利用しない。

- `amend MESSAGE` はメッセージ修正。`--draft CHILD_ID` で、元の版から別作業に記録した直接の子の内容も反映する。
- `split x y` は先に x,y の変更を記録し、残りを後段にする。`squash MESSAGE` は直前の直線的な2件をまとめる。空の分割・merge をまたぐ編集は拒否する。rename の両端は同じ側に含める。連鎖した rename もまとめて扱う。対応情報が不明なら安全のため split できない。
- `undo ORIGINAL_REQUEST` は直前のローカルな履歴編集を取り消す。`successors OLD_ID` は操作ごとに旧版と後継列を返す。同じ版を並行 amend した場合は両案が残る。後続の自動移植はしない。

履歴編集後の三者統合では、履歴を短くした後の親と、変更を比べる基点を区別する。例えば、x を追加した版から一方が x→y、他方が x の削除を `amend --draft` で行った場合、両方の draft から x のある版に戻って比較し、競合を返す。前身だという理由だけでは fast-forward しない。編集の対応関係が未取得なら完全な履歴を補い、分割の前半しか比較できないときは後半まで含む版を指定する。`cargo test --test amend_merge` で同一 DB と別 DB 交換後の例を確認できる。

別々に `init` した A、B の DB 間で、A 側 `send HEAD new.bundle` → B 側 `receive new.bundle REQUEST`。内容・索引・親履歴・後継の旧版を含む完全な履歴を渡す。出力は新規ファイル限定。要求の識別範囲は受信 DB と送信ストア ID、同じ要求 ID に異なる内容は拒否。受信した ID から `branch` または `propose` を実行するまで先端は変わらない。指定した版の生成操作だけをたどり、過去の版を再度指すだけの `undo` はローカル操作として転送しない。取り消した版を明示指定した場合や、その版が送る履歴の祖先なら転送対象になる。未完了の転送で残り得るのはハッシュ検証済みの不変データであり、公開や検証の結果は転送しない。`main` 採用時は親を含め全参照先の完全性が必要。P6からは検査済みの範囲を再利用できる。

履歴編集した版は、作成した操作と前身の版（内容修正では指定した draft も）を完全履歴に含める。`fetch-index` / `fetch-paths` は履歴編集の関係を取得しない。全ファイルが読めても、関係が不足したまま `send` や `main` 採用はできない。元のストアから対象版ごとに `send` → `receive` で補う。並行した別案はそれぞれ明示的に送る。split の前半だけから後半を暗黙に公開しないため、完全転送・公開には分割の最終版を含む履歴を指定する。

`send` / `receive` は信頼する相手とのオフライン交換用で、bundle 自体に認証・暗号化はない。通信には別の `serve-once` / `remote`、検査キャッシュ回収には `gc` を使う。機密情報を含む履歴を渡さないこと。1オブジェクト16 MiB、転送本体合計2 GiB、200万オブジェクトが上限。従来のJSON一覧が16 MiBを超える場合は、P10から固定長の一覧レコードを使う（受信側もP10以降が必要）。部分取得には `fetch-paths`、部分提出には `sync-since` を使う。

`cargo test --test replicas`：分割、統合、内容修正、取消し、別ストアでの並行 amend と分岐、切断・逆順・再送・破損・不足、検証後に main が進んだ場合の採用拒否と再検証（A08・A10）。
