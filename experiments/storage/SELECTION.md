# ストレージ選定：同期差の切り分けと短い検証

**これは最終順位ではない。** [事前計画](SELECTION-PLAN.md) のうち、同期条件、共通契約の動作確認、通信、ハイブリッド、プロセス復旧を扱う。Apple M4 Pro、macOS 27.3.1、APFS、rustc 1.101.0、release。通常CLI・既存DB・P20作業ツリーは変更していない。

## 同期方式を先に揃える

実験バイナリだけにリンクした [計測器](src/sync_meter.c) で同期の入口と戻りを記録。開始後に入った呼出しを数え、窓を閉じてから進行中の計数が完結するまで待つ。I/O中は計数用ロックを持たない。集計はスレッド横断の和。バックグラウンドI/Oも含む。これは同期APIと返り値の検査で、電源断時の媒体保証ではない。

`30b9b07` で同じ4 KiBを128回追記し、再開後の全件を照合。各セル128回の同期、エラー0。以下は3周の各パーセンタイル（nearest rank）の中央値、単位µs。SQLite はWAL、`synchronous=FULL`、自動コミットで1行ずつ挿入。通常ファイルとの配置・書込量の差は残る。

|設定|実際の同期|p50|p95|
|---|---|---:|---:|
|SQLite 指定なし（読戻し0）|fsync|161.6|274.0|
|SQLite fullfsync=OFF|fsync|114.9|190.8|
|SQLite fullfsync=ON|F_FULLFSYNC|3,963.6|4,112.4|
|File::sync_all|F_FULLFSYNC|3,957.8|4,097.7|
|File::sync_data|F_FULLFSYNC|3,957.6|4,912.0|
|fsync|fsync|75.4|164.5|
|F_FULLFSYNC|F_FULLFSYNC|3,963.8|4,690.0|

`48e9e38` の同期診断は全方式同じ4万パス、2変更、W1、**32記録**、共有構成、3周。各方式は同じP20アーカイブ付きバイナリで実行。入力ハッシュは全30セルで `a37e593f7f1b…`。1件ごとに直前の先端を照合し、全オブジェクト・新先端・受理票を確定してから応答。別プロセスで初回要求を再送し、全行を準備時のオブジェクト列と照合した。下表は各列の周別中央値。左の同期回数が fsync、右が F_FULLFSYNC。W1 の集約は上限16、待ち0で集約相手がいない。

|方式|件/秒|p50 µs|同期回数|同期合計 ms|
|---|---:|---:|---:|---:|
|SQLite 現行|1,733.8|339.3|37 / 0|6.7|
|SQLite fullfsync=ON|142.7|5,099.4|1 / 36|196.1|
|Fjall SyncAll|194.1|4,062.2|0 / 32|160.2|
|Fjall 集約|198.4|4,043.5|0 / 32|155.4|
|redb Immediate|150.3|5,823.1|0 / 33|189.5|
|追記ログ|156.2|6,974.6|0 / 32|199.5|
|追記ログ集約|267.0|3,952.6|0 / 32|117.4|
|P20 Segment|27.9|35,990.2|0 / 64|233.1|
|RocksDB 同期WAL|2,222.7|86.4|33 / 0|5.9|
|LMDB 既定同期|1,404.5|713.6|32 / 0|16.1|

- SQLiteの現行とONで、過去の追記ログとの差を説明し得るほど同期コストが変わった。**現行SQLiteが本質的に速いとも、ONなら他方式が優れるとも結論しない**。SQLiteのONでも全呼出しがF_FULLFSYNCではない。周別の件/秒は現行1,734/1,723/1,801、ON 189/143/99、Fjall 194/201/164、追記265/150/156、RocksDB 2,223/1,278/14,671。短い試験の変動は大きい。
- 4千パス・2変更・W2×各4回で、10方式×独立／共有の20セルも全行一致。独立は閉じた初期状態をAPFSで複製した別DB、共有は同じDBの別先端。Fjallは楽観トランザクション、redbは1ストア内での書き手排他、RocksDBは先端検査とWriteBatchを共通mutexで直列化、LMDBも同じ外側の失敗防止ロックあり。P20は1 Writer 1ハンドル、二段階同期。共有ログは単一の書き手であり独立DBをまたぐ集約ではない。
- P20 S1以前の同一ホスト共有ログ対照は `target/p19/p20-start/s1-group-{W}-{対}-{上限}/stdout` のハッシュを対応する `*-ok.json` と照合。16記録/Writer、上限1 vs W1/4/16で上限16/4/16。最初の要求開始から最後の応答までの件/秒の対別比中央値は1.087/2.096/11.187。W16の同期試行回数中央値516→48。別実装・入力なので今回のFjallの実測の代用にはしない。

## 障害時の合否

[復旧手順](RECOVERY.md)。`30b9b07` では同期が完了していない可能性があるSQLiteの受理票が追加同期なしで見えたため、行一致の判定だけでは不十分だった。`48e9e38` の選定用アダプタでは、残ったWALのチェックポイント完了を初回再送前に要求。同期直前停止・EIO後いずれも、現行でfsync 3回、ONでfsync 1回とF_FULLFSYNC 2回を観測した。通常の本体やP9の再開保証は別途要検討。

全10方式で同世代競争、応答後停止、同期直前停止、同期エラー、実際に正の短い書込を返した後のエラー、ENOSPCの計60件が合格。再送側は未修復の原本を最初に開き、検算側は停止時の別コピーを開く。入力から再構築した全行に加え、先端から親・木・内容・受理票を別ロジックで照合した。派生到達索引の破損検出・再構築は[ハイブリッド実験](HYBRID.md)で評価。各DBエンジン内部の壊れたページを修復できるという意味ではない。

## 再現と原本

以下の全方式の手順は当時の版（`48e9e38`、調整は `5b060fb`）の記録。現行ランナーは対象を2方式に限定し、`tune` を再実行しない。最新の再現手順・外付け領域の指定は[選定資料](DECISION.md)を参照。

`target/selection/30b9b07/` に単体同期・TCP・木・履歴・分離保存の原本、`target/selection/48e9e38/` に `pilot.jsonl`, `sync.jsonl`, 各方式名の復旧JSONL。各ディレクトリの `environment.txt`、`p20.build.json` にビルド・ライブラリ・実ロック・版情報を保存。フル測定の表に旧試行や予備値を混ぜない。`cbc3c24` のW1 448件予備調査では別生成時に著者IDが変わった。以降は実験専用の空DBで著者を固定し、同じ入力ハッシュを要求している。

macOS arm64、Xcode、Rust、Python 3.11以降（tarfile の data filter 対応版）、libclang を使用。P20は未マージのオブジェクト `d70c7aa912206d78539638e3da12ef901f5f64d0` がローカルに必要。未取得なら作業ツリーから補完せず正確な版を用意する。アーカイブ内だけに監査用のキー列挙を追加。P20以外は通常ビルドでも個別に `--modes` を指定できる。以下は新しい出力先を使用する。

```sh
# リポジトリ直下
export CARGO_TARGET_DIR="$PWD/target/selection/cargo" LIBCLANG_PATH=/opt/homebrew/opt/llvm/lib
mkdir -p "$CARGO_TARGET_DIR"
out=$(mktemp -d "$PWD/target/selection/observations.XXXXXXXX") # 結果の保存先
cd experiments/storage
cargo fetch --locked --target aarch64-apple-darwin
cargo fmt --check
cargo clippy --release -j2 --offline --locked --features selection,sync-meter --all-targets -- -D warnings
cargo test --release -j2 --offline --locked --features selection,sync-meter
python3 -B -m unittest test_selection
python3 -B p20_build.py "$out/p20" > "$out/p20.json"
python3 -B selection.py "$out/p20" pilot "$out/pilot.jsonl"
python3 -B selection.py "$out/p20" sync "$out/sync.jsonl" --layout shared
for arg in sync-probe transport history tree hybrid; do
  "$out/p20" "--$arg" > "$out/$arg.jsonl" || exit 1
done
for mode in sqlite sqlite-full fjall fjall-group log log-group redb rocksdb lmdb p20; do
  "$out/p20" --recovery "$mode" > "$out/$mode.jsonl" || exit 1
done
```

`selection.py` の `tune`, `common`, `scale`, `long` は別の高書込量試験。同期診断を448回の共通試験の代わりにしない。チューニングでは各エンジンの通常経路と、キュー経由の上限1を別々に置く。`choose_groups.py` は各候補と通常経路を同じ周で対にし、条件が揃った198セルのみ集計する。
