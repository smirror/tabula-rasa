# v2 オフライン変換器の独立レビュー

**判定：指定のビルドで作った reader と正規の `tabula-import` を、旧ストア停止中に使う条件では、移行対象の行・BLOB の独立照合、原本の保全、不一致時の公開防止、現行 crate からの SQLite 分離をコード上で確認した。** ただし、任意の reader が固定版の `Repo` を使ったことを変換器が証明するわけではない。ヘッダーも含めた全バイトの独立一致、という厳密な条件は満たさない。また、現行の移行手順例では必須引数が欠けている。

## 対象と方法

- 対象 HEAD：`b4218fd3eb65eef3fea8c2ec154a0407ce9d70e4`。差分の起点：`94c54772c93c06ba4301df05e6ca400cafcf3d5d`。旧版：`b9f5377f75d069def9a88e75e51b041863e38c93`。`git rev-parse` で照合した。
- `repository root` で `git diff --check b9f5377..b4218fd3eb65eef3fea8c2ec154a0407ce9d70e4` を実行。診断なし、終了コード 0。
- Bash で `git diff --stat 94c5477..b4218fd` と同範囲のパス限定 `git diff` を実行し、変更された `tools/` の全6ファイルを確認。`git grep` と対象ファイルの読解で旧 `Repo`、現行 importer、公開処理、依存関係まで追跡した。ビルド、テスト、実データ変換、ネットワーク操作は実施していない。

## 実際のデータ経路

1. **旧版の使用とその限界。** `tools/build_v2_reader.py:10–55` は旧版の完全な SHA を指定し、置換オブジェクトを無効にして `git archive` する。展開先だけにアダプターと入口を追加し、旧 manifest・lockfile で `cargo build --locked --offline` する。`tools/legacy_v2_export.rs:72–184` は `Repo::open` し、`repo.actor` と `tracks_delivery()` をヘッダーに使う。`tip("main")`・`tip("work")` は検査用で、実際の行は旧 `Repo` の `pub(crate)` 接続 `repo.db` に対する SQL から出す。公開 API だけで全表を読む方式ではない。`tools/migrate_v2.py:228–320` は `--reader` 必須で、照合済みの reader 出力そのものを転送する。Python だけで代替送信する分岐はない。一方、実行ファイルの由来は検証せず、同じストリームを返す別プログラムも受け入れる。固定されるのはビルド元である。
2. **原本と照合用 DB の分離。** 旧版 `src/store.rs:193–258` は読み書き可能で開き、`cert::install` や DDL を実行し得る。`tools/migrate_v2.py` の `stamp`・`migrate` は原本と副ファイルの名前、種別、リンク数等を検査し、本体と存在する WAL だけを一時領域にコピーする。SQLite での WAL 処理・スキーマ検査はコピー上で行い、`query_only` のトランザクションを照合基準に保つ。`db.backup` で作った**別の DB** だけを旧版に渡すため、旧版の open が移行対象の値を変えても照合基準まで一緒には変わらない。コピー後と最終チェックサム送信前に原本側のメタデータを再照合する。排他ロックや原本の全バイト再読ではなく、最終照合後の競合は防げない。
3. **照合範囲。** `tools/migrate_v2.py` の `validate`・`records`・`checked_stream` は表順・件数、主キー順の行 JSON（改行、提出 `rowid`、BLOB 長を含む）、生 BLOB、末尾 EOF を検査する。行と BLOB は期待バイト列との完全一致が必要。先頭行だけは JSON を再直列化して比較するため、キー順や空白の差は許す。受信した先頭行を含む全転送バイトは SHA-256 の対象だが、これは独立したヘッダーのバイト比較とは異なる。SQLite の物理ページや、出力値に影響しない旧版コピー上の変更も比較対象外。
4. **公開条件。** `checked_stream` は一致した部分から送るが、EOF、reader の正常終了、原本の再照合がそろうまで末尾のチェックサムを送らない。`src/bin/tabula-import.rs` → `src/migration.rs:219–248,509–637` は `Stream::finish` で末尾65バイトと EOF を要求し、再オープン後の検証も行う。`src/kv.rs:30–94` の `publish` は作業ディレクトリでの処理が成功した後だけ、置換禁止の rename で公開する。途中の書き込みは公開ではない。不一致なら正規 importer は公開に到達しない。任意の `--importer` の挙動や、公開後の親ディレクトリ同期失敗まで未公開とする保証ではない。
5. **依存の境界。** 対象 SHA のルート `Cargo.toml` は `rocksdb = 0.25.0` を固定。`Cargo.toml`、`Cargo.lock`、`src`、`build.rs`、`examples`、`tests` に対する `git grep -i -E 'sqlite|libsql'` は該当なし。Python の `sqlite3`、旧版用アダプターの `rusqlite`、別の `experiments/storage/Cargo.toml:28` は現行製品 crate の依存ではない。ビルド済みバイナリのリンク調査はしていない。

## 試験差分と未確認点

- `tools/test_migrate_v2.py` の新規 `test_legacy_rows_are_authoritative_and_independently_checked` は別 fixture と reader 出力の照合、転送内容・ダイジェストの一致、切断・余分な末尾・`work` の置換の拒否を検査する。`test_offline_wal` は無出力の `/usr/bin/true` で公開なし・本体と WAL 不変を確認する分岐を追加。前者は `TABULA_V2_READER`、後者はさらに `TABULA_IMPORT` がなければスキップされる。
- `tools/test_migrate_paths.py` は既存試験の引数追従。`tools/verify_v2.py` は同じビルダーで旧 CLI と reader を用意し、実変換に `--reader` を渡す。チェックサム欠落時の未公開や原本側ハッシュの既存検査もこの経路を使う。以上は試験コードの確認であり、合格報告ではない。
- 新規試験には、reader が受け取ったコピーを変更してから出力するケースや、同長の生 BLOB だけを変えて実 importer で未公開まで確かめるケースはない。`docs/migrate-v2.md:3–12` の例には reader のビルドと `--reader` 指定がなく、掲載コマンドのままでは引数解析で停止する。

## 修正後の独立再確認（`3332e08`）

**再判定：既定の変換経路では、初回に指摘した reader の選択、ヘッダーのバイト照合、手順例の引数不足は解消した。** 上記は `b4218fd` 時点の初回判定である。修正後も、実行ファイルを明示指定する場合はその由来を利用者が確認する必要がある。

### 範囲と方法

`git rev-parse HEAD` で対象を `3332e082685820c7379dbda6eb25bbabefc0be18` と確認した。Bash で初回対象 `b4218fd3eb65eef3fea8c2ec154a0407ce9d70e4` からの `git diff --stat` と `git diff`（下記3ファイル）、および `git diff HEAD -- docs/migrate-v2.md` のみを再評価した。手順書の変更は確認時の作業ツリーにあり、対象コミットには含まれない。ビルド・試験・変換実験は実施していない。

### 根拠と残る条件

- `tools/migrate_v2.py` の `migrate` と CLI：`--reader` を省略すると、同じディレクトリの `build_v2_reader.py` を `-I` で起動し、一時領域に reader を作る。初回に確認した固定版 `b9f5377f75d069def9a88e75e51b041863e38c93` の `Repo` を使う経路が既定になった。ビルド失敗は `check=True` で停止し、Python 単独の読出しには切り替わらない。明示した `--reader` は自動ビルドを通らず、由来の認証もない。
- 同ファイルの `checked_stream`：受信ヘッダーを解析し直す代わりに、独立した照合用 DB から得た期待ヘッダーをキー順固定・空白なしの UTF-8 JSON にして、改行込みで受信行と直接比較する。既存の行・生 BLOB・EOF 検査と合わせ、**reader の出力全体**が照合対象となる。SQLite ファイル自体の物理的一致を意味しない。
- `tools/test_migrate_v2.py`：ヘッダー先頭への空白追加を拒否する検査と、旧版用コピーだけで `invalidate_update` を削除し、`objects.data` を同長のゼロ列に置換してから reader を起動する検査が加わった。後者は `objects` の不一致、出力先の不在、入力本体・WAL のバイト不変を要求する。旧版の起動による変更を模擬する試験で、旧版自身がこの変更を行うという意味ではない。`tools/verify_v2.py` は hub で既定ビルド、terminal で明示指定を通す構成になった。いずれも試験の記述を確認したもので、実行結果ではない。
- 未コミットの `docs/migrate-v2.md` はローカルに必要な旧版と依存、既定のオフラインビルド、事前ビルド例、実行ファイルの信頼条件、二つのコピーの役割を明記した。従来の `--reader` なしの例は修正後の CLI と整合する。
- 原本と照合用コピーの分離、チェックサム送信による公開制御、現行 crate の SQLite 非依存について、今回の差分に初回判定を変える変更はない。停止中の入力と正規 importer を前提とし、変更のない Rust 実装や依存関係は再調査していない。
