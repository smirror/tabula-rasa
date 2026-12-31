# RocksDB移行の検証記録

## 現行版：復旧の確認手順

現行の保証は[保存形式と同期境界](rocksdb-format.md#同期並行利用と復旧)を参照。以降の旧版の件数や実行時点の公開状態は、現行版の合否を示すものではない。

- `cargo test --locked --lib kv::`：書込み中の子プロセス終了（WAL同期後・応答番号更新前）、未完の末尾、応答済みの末尾欠落、途中の通番が抜けた状態、通番の循環とチェックポイント、旧形式の下限を分けて検査する。途中の欠落試験は、復旧後に残るはずの状態を合成したもので、媒体障害そのものの再現ではない。
- `cargo build --locked --bins` の後に `python3 -B tools/verify_wal.py --cli target/debug/tabula-rasa --scratch "$scratch"`：`scratch` には空き容量のある既存の作業用ディレクトリを指定する。合成DBへの8 MiBの追記途中で、この試験が起動したCLIだけを強制終了する。再開した先端と提出の受理票をDB外の期待値と照合し、同一要求の再送・履歴の監査・両ファイルの復元を確認する。停止が間に合わない場合は成功とせず、決定的なCI試験とは別に実行する。
- SQLite v2 の移行先については `tools/verify_v2.py` で、`sync-wal` の識別子と `TABULA-ACK` を確認する。旧 `sync-floor` の動作確認には代用しない。

## 旧版：移行時の検証対象

起点 `b9f5377f75d069def9a88e75e51b041863e38c93`（PR #26を含むmain）、本体 `4573101668faac977ae2c1fc3429d5019c599466`、旧版読出し・照合・移行試験 `3332e082685820c7379dbda6eb25bbabefc0be18`。両者の間に本体、依存、通常テスト、サンプルの変更がないことを `git diff --exit-code 4573101..3332e08 -- src tests examples Cargo.lock Cargo.toml build.rs .github` で確認。対象はローカルの `tabula/rocksdb-migration`。実データの移行、配布、push、PR作成は行っていない。[保存形式の対応表](rocksdb-format.md)・[移行と切り戻し](migrate-v2.md)。

## 追補：同期WALの末尾が未完の場合

上記の旧検証版とは異なり、PR #30 の `sync-wal` では未完の末尾からの復旧を許可した。[保存形式ごとの保証](rocksdb-format.md#同期並行利用と復旧)を参照。

- `cargo test --locked --lib incomplete_wal_tail`：2件目の応答前の失敗を注入し、閉じた合成DBで、WALの分割レコードをブロック境界・断片途中の2通りで切る。復旧直後の論理状態が1件目の直後と一致し、両要求の再送後も世代が1回だけ進み、再起動後も両版の内容が一致する。旧 `sync-floor` は未完の末尾を従来どおり拒否する。末尾の1バイト反転の拒否は別の `damaged_wal_cannot_reopen_at_an_earlier_generation` で確認した。
- macOS の開発版CLIでも、4 MiBの記録中に子プロセスを強制終了した。停止後のWAL長が1・2・3 MiBの3件すべてで、世代1で再開し、1件目の再送と2件目の二重送信後に世代2、両ファイルの復元内容一致を確認した。電源断や外部からの切り詰めを検知できるという保証ではない。

## 再現条件

macOS 27.3.1 arm64、rustc 1.101.0、Python 3.15.3、OpenSSL CLI、libclang。公開依存は既存のCargoキャッシュを使用。`--offline` は必要な依存が保存済みの場合。`$scratch` は空き20 GiB以上の専用一時領域、`TMPDIR` にも同じ場所を指定する。検証時は外付けの一時ディレクトリをPythonの `TemporaryDirectory` で管理し、終了時に残存なしを確認した。

```sh
export TMPDIR="$scratch" RUST_TEST_THREADS=2 CXXFLAGS=-g0
# macOSで必要な場合：export LIBCLANG_PATH=/opt/homebrew/opt/llvm/lib
cargo build --offline --locked -j2 --bins
cargo test --offline --locked -j2
cargo test --offline --locked -j2 --all-features --all-targets
cargo clippy --offline --locked -j2 --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
cargo tree --offline --locked --all-features -e all
# 該当なし（終了コード1）を確認
rg -i 'sqlite|rusqlite' Cargo.toml Cargo.lock src tests examples .github
otool -L target/debug/tabula-rasa target/debug/tabula-import
export TABULA_IMPORT="$PWD/target/debug/tabula-import" TABULA_V2_READER="$scratch/tabula-v2-export"
python3 -I tools/build_v2_reader.py --scratch "$scratch" --output "$TABULA_V2_READER"
python3 -B -m unittest discover -s tools -p 'test_migrate*.py'
python3 -B tools/verify_v2.py --cli target/debug/tabula-rasa --importer target/debug/tabula-import --scratch "$scratch"
ruff check --no-cache tools/{build_v2_reader,migrate_v2,verify_v2,test_migrate_v2,test_migrate_paths}.py
rustfmt --edition 2024 --check tools/legacy_v2_export.rs
git diff --check b9f5377..HEAD
```

## 観測結果

- 通常版168件成功、全機能・全ターゲット174件成功。いずれも失敗0。重複を含むので合算しない。各1件は既存の `tests/large_transfer.rs` の40万パス試験で、大規模書込は対象外のため無効のまま。ビルド、fmt、Clippy（警告禁止）、Ruff、差分検査が成功。
- `src/kv/tests.rs`：世代の競合は1件だけ確定。同期書込の直前・直後に失敗を返すテスト用の注入点で、成功が返らないこと、他ハンドルも継続できないこと、再開後の未反映または一括反映、再送後1回だけの更新を確認。OSの実I/O障害や機器の電源断を起こした試験ではない。`record::tests::a09_process_stop`、`gc_crash_boundaries`、`process_death_after_a_frame_is_resumable` は試験専用の子プロセスを停止して再開した。
- `tests/policy_rotation.rs`：一時証明書とループバックの実CLIで、常駐共有先の稼働中に別プロセスから権限を変更。全機能版では採用の直前に権限を取り消し、先端と提出票が変わらないことも確認。
- 旧版の読出し・本体の取込バイナリを指定し、移行用Python試験13件成功、スキップなし。無出力のreader、ヘッダーの余分な空白、欠落・変更・余分な行を拒否。旧版用コピーだけの生BLOBを同じ長さの別データにした場合も、照合不一致でチェックサムを渡さず、実インポータの出力先が未公開、旧DB・WAL不変であることを確認。拒否試験ではインポータが `truncated v2 stream` や `failed to fill whole buffer` と出力する。WAL付き入力、検証できない末尾、予約名の別表記、未知形式、権限とモデル履歴の不整合、既存の出力先を検査。
- `tools/verify_v2.py`：起点のGitアーカイブから旧版CLIを隔離ビルドし、共有用DBと途中まで同期した端末用DBを生成。末尾を切った変換ストリームを拒否し、未公開のまま再試行できた。全表の件数・全キーと値・オブジェクトID・各先端の参照先をインポータが再開照合。変換後と旧版コピーで履歴、改名のID、書換え、記録・採用の再送、保留票の新規採用、部分同期の再開と再送、監査結果が一致。変換後の同じ世代に別々のCLIから同時に記録を要求。成功は1件、他方は `stale tip`、世代の増分は1。成功側の再送結果と失敗側の再拒否も旧版コピーと一致。原本一式のSHA-256は開始時と終了時で同一。切り戻しは原本とバイト一致のコピーで旧版の先端と受理票を照合した。
- 依存グラフと両実行ファイルのリンク先にSQLiteなし。`rg -i 'sqlite|rusqlite' Cargo.toml Cargo.lock src tests examples .github` は該当なし。旧DBファイルの通常起動を拒否し、変換手順を案内、内容不変。旧版リーダーとその検証6ファイルは通常ビルド外。以前の比較実験、`tools/p*` 等の実験用コードと結果資料は当時の版を前提に保存した。

## 旧版読出しの再検証

初回監査では、検証データを旧版で作るだけで変換時の読出しがPython単独だった点と、独立レビューの記録不足を指摘された。`b4218fd` からは旧版 `Repo::open` と同じ接続で全行を出力する。`3332e08` では共有先を変換時に固定SHAから自動ビルドしたreader、端末を事前に同じ版からビルドしたreaderで変換した。旧版から出力されたヘッダー・各行・BLOBを、旧版に渡していない照合用DBの期待バイト列と照合し、実インポータで再度照合した。上記の実旧版との操作比較・競合・中断・再送・切戻しをこの経路で再実行し、終了コード0。一時領域には事前に作ったreaderだけが残り、外側の `TemporaryDirectory` 終了後に領域ごと消えたことを確認。

この実行での合成原本のSHA-256（actorが毎回異なるので固定の期待値ではない）：共有先 `31860827bc39ec2276636a24cb183e69d4d066eba6358a1af907b43f5a6aecce`、端末 `9c3567d83211dfe6666a1fce592d37efc88b9bb22761912877fc7220d68a1a1a`。

## レビューで行った修正

[独立レビューの担当・対象SHA・判定原文](rocksdb-review.md)と[旧版読出し経路の独立レビュー](rocksdb-reader-review.md)。

- 常駐中に管理操作を妨げるロックをプロセス間で譲渡可能にした。単独の受信書込にも認可改訂の再検査を適用。確定済みの同一要求は証明オブジェクトが失われても受理票から再送でき、新規採用には証明が必要。
- ディレクトリの差し替えと待機期限を検査。監視スレッドが一時的に保持する参照を再開時の利用者と取り違えないようにした。移行先と旧版の予約名の衝突を拒否し、ポリシーとモデル履歴の検証を追加。再利用された旧WAL末尾も検証できなければ移行せず、手順書で復旧条件を説明した。
- `c83e8d3` の独立差分レビューの4件に `32a8751` で対応。WALを厳格に復旧し、破損バイトを含むログの拒否を確認。Linuxでの公開をmuslでも使える置換禁止システムコールに変更。旧版の因果パッチは `Lab` と同じ順で再生検査し、誤った依存・frontierを拒否。未採用の提出だけを参照する索引を作成し、移行、採用、失敗時の巻き戻し、再送後を確認した。
- 再レビューの2件に `4573101` で対応。合成DBで直前の完全なバッチ境界までWALを短縮し、同期済みの書込番号に達しない場合は2回続けて再開を拒否した。同期後に応答が不明になった場合は番号を復旧して再送できた。保留索引のない試作版の識別子も拒否した。最終の独立ソースレビューではこの2件について新たな阻害要因なし。再レビュー担当はGit差分を直接取得できず、作業ツリーのソースを検査した。実行担当が `4573101` と対象ファイルの一致を確認した。

## 検証の限界

実行はmacOSの開発ビルド。`aarch64-unknown-linux-musl` は `publish_dir` を取り出し固定依存で `cargo check` したのみで、Linux全体のビルドや実行は未確認。リリースビルド、実機の電源断、実データ、大規模書込・性能測定は実施していない。実際の旧版CLIが生成した2つのDBは全行照合したが、任意の利用状況を網羅するものではない。変換の照合用キー・ハッシュと因果パッチ履歴の保持にはデータ量に応じてメモリが必要。
