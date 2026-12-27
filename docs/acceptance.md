# Issue #1：受入結果と制約

P0〜P4 の Unix 向け PoC。少数のパスだけの取得・確認・記録は実行できる。統合と公開は同じ費用ではない。特に **40万件の初回 main 採用は約5.16秒**。単一 DB の書込み競合と、全履歴をたどる公開前の完全性検査が次の改善対象。実データを唯一のコピーとして預ける段階ではない。

## 何を確認したか

`cargo fmt --all -- --check`、`cargo clippy --all-targets`、`cargo test` を各段階で実行。ローカルの累計テスト数は P0: 2、P1: 6、P2: 9、P3: 13、P4: 20。P4 は `cargo test --release --locked` でも20件合格。以下は実際の試験の対象であって、任意のインターリーブに対する証明ではない。

|要求|受入条件・観測|実装と再現先|
|---|---|---|
|R01 全体状態|A01/A02/A07 で全件 map と永続版の全4,000パスを照合。確認後の再編集を拒否し、x だけ記録した後の y の記録で x を戻さない。|`src/record.rs`、`src/tree.rs`、`cargo test --test persistent`|
|R02 範囲付き操作|A01/A12。2件の変更に無関係な既存ファイル内容を必要としない。重複内容の照合を含む例では索引62読取り、12新規、既存内容2 byte 読取り。|`tests/persistent.rs`、`examples/scale.rs`、下記の計測|
|R03 共有|A03/A05。固定版を参照し、明示した通常ファイルだけを専用実体にする。未展開ファイルをリンクとして全件列挙しない。|`src/view.rs`、`src/work.rs`、`cargo test --test views`|
|R04 履歴編集|A08。split/squash、内容 amend、別ストアでの並行 amend、旧版の参照、対象限定の取消しを確認。|`src/history.rs`、`cargo test --test replicas a08`|
|R05 独立記録|A03/A06/A09。2接続各4回の記録と、同一先端の競合で片方だけが成功することを確認。ロック取得拒否後の再試行も検証。|`tests/views.rs`、`tests/boundaries.rs`、`src/record.rs`|
|R06 同じパスの別案|A04/A05。直接書込み、一時ファイル置換、実行属性変更後も基点・別案が不変。リンク、範囲外のパス、既存出力への復元は拒否。|`cargo test --test views a04`、`tests/reference.rs`|
|R07 部分取得と再送|A02/A07/A09/A10。未取得の経路にある rename 先は拒否。不在の証明だけ追加取得した後は全件版と同じ Snapshot。独立 DB で切断・逆順・再送・破損・不足を試験。|`src/fetch.rs`、`src/sync.rs`、`cargo test --test boundaries`、`cargo test --test replicas`|
|R08 固定入力|A06/A11。検証コマンドは指定した入力と依存だけを一時展開。失敗、入力の書換え、古い検証結果による採用を拒否。受信と採用で作業中の内容は不変。|`src/integrate.rs`、`tests/views.rs`、`cargo test --test cli`|

障害試験：`cargo test -- --nocapture`。A09 の子プロセスをオブジェクト保存直後・先端変更直後（ともに未確定）・確定後応答前で停止。再オープン＋状態確認＋再試行は各1回で735、723、388 µs。確定済みの再送は同一 ID を返した。電源断・装置故障・異常な外部プロセスによる同時書換えは未検証。`tests/boundaries.rs` は未対応形式と過大入力も拒否。別 fixture は同一ディレクトリ4,096件と、240 byte の深いパスの4 MiB binary。初期記録と読戻し1.02秒、続く256回の小更新430 ms、既存 blob 読取り0 byte（debug、1回）。

## A12 再現手順

[測定前に固定した基準](measurement-plan.md) はコミット `219d926`。本測定のコードは `a03daf8`。macOS 27.3.1 arm64、14 CPU、64 GiB、内蔵 APFS SSD、Rust 1.99.1、Python 3.15.3、Git 2.54.0、jj 0.48.0。`/usr/bin/time -lp` の macOS 出力形式を使う。出力は新しいファイル名を指定する。実験用 DB・作業コピーは一時ディレクトリで自動削除する。

```sh
cargo build --release --locked --bins --example scale
mkdir -p target/trials
TMPDIR="$PWD/target/trials" python3 -B tools/measure.py target/trials/run.jsonl
python3 -B tools/report.py target/trials/run.jsonl
```

`tools/measure.py OUT 4000` なら小さい規模だけ、`OUT controls` なら CLI 比較だけ。`tools/report.py` に同一試行の分割ファイルを並べることもできる。データを他の試行と混ぜないこと。今回の生データは作業環境の `target/measurements-v1/` に保存し、リポジトリには集計のみを含める。`cargo clean` は生データも削除する。

- [内蔵 SSD、本測定](results.md) `a03daf8.jsonl`（4,285行、SHA-256 `d08b6636825ff1ac806d12bc4acd654ebc6d5fdbb2c70593781bcf3e7abebb06`）。N×K×W の27条件、計3,969記録。全条件で継続記録 p95 と I/O 基準を達成。各作業の履歴を基点まで逆にたどって選択パスと隣の作業のパスを確認した。既存 blob の読取りは記録中0 byte。K=2、W=1 の p95 は N=4,000/40,000/400,000 で 573/605/815 µs。40万件の先頭・末尾の2パス取得は索引等を含め9,207 byte（内容26 byte）。
- [外付け USB APFS SSD、初期試行](usb-early.md) `diagnostic.jsonl`、`controls.jsonl`。確認票のストア束縛と `--at` 追加前。最初の `scale.jsonl` は N=4,000 の途中で終了1、595行。標準エラーを保存しておらず原因不明。以降はエラーも表示するよう計測器を変更。小規模の再試行では9条件中6条件で遅延未達、最大12.37秒、ロック取得待ち最大12.36秒。内蔵での予備測定は `local.jsonl`、`local-controls.jsonl`。予備測定と最終版の結果は合算していない。
- [外付け USB、最終版での追加試行](usb-results.md) `a03daf8-usb.jsonl`。同じ N=4,000 で9/9達成だが最大約775 ms。ばらつきが大きく、コード変更による改善とは判定しない。外付けでの全規模達成は主張しない。

### 読み方と限界

- N ごとに1プロセス、K、W の昇順で同じストアに作業を追加。各作業で初回1回と継続20回。作業準備は接続・分岐・K 件展開。継続 p95 は指定内容を確認し、実ファイルを再読して確定するまで。初回は新規の接続・ビューであり OS キャッシュを空にしていない。最大列は継続時の最大。ロック欄は `BEGIN IMMEDIATE` 所要時間。アプリ側の更新再試行は0、SQLite 内部の待機回数は未計測。
- 記録/s は同時開始から全員の終了まで（初回とファイル書込みを含む）。採用/s は各 N で検証済みの初回採用1回の逆数で持続処理量ではない。採用は全参照をたどるため N に伴い遅くなる。CPU・最大 RSS は初期投入、照合、後片付けを含む。初期化欄はデータ投入のみ。割当差は作業開始前後の `st_blocks × 512` の差。WAL 再利用を含み、正味の共有ブロック数は不明。論理的な seed 内容量は 13N byte。取得量は送信元の object payload 読取りであってネットワーク転送量ではない。
- CLI 比較は各ツール別に初回＋20回。Git はパス指定 `status` と `commit`、jj は `status` と `commit`、本実装は `check`、確認票の保存と `record`。プロセス起動を含む。Git worktree と本実装は既存ストアから作業開始。Git sparse はローカル partial clone と cone/sparse-index の設定を含み、試行中に full index への展開警告が21回出た。jj はローカル clone で4,000件展開後に3,000件を除いた。各ツールで指定範囲、履歴編集・整合性の保証、既定の耐久性が異なるため、今回の時間差で一般的な優劣を決めない。

## ADR：方式選定

D01〜D06 は [操作契約](contracts.md) の選択を採用。D03 の透明なファイルシステムやリンクの比較実装は採用していない。試験したのは独立した通常ファイルと未展開の共有参照のみ。

|ID|採用と根拠|失う保証・再検討条件|
|---|---|---|
|D07|種別付き SHA-256 と SQLite WAL、永続 byte radix tree。全件 map の複製に対して K=2 の索引新規数は全 N で14。先端世代と再送結果は同一トランザクション。|単一 writer。巨大ファイルの chunk 共有、安定 FileId、別名追跡はしない。長いロック待ちや大きな binary の増加時に再検討。|
|D08|経路単位の取得と、信頼する別ストアへの完全履歴 bundle を分ける。到着順に依存せず受信だけで公開しない。|DB の識別子は認証ではない。差分配信・常時接続・GC なし。大きな履歴でヘッダ上限や公開待ちが問題になれば取得済み情報と完全性の増分検証を検討。|
|D09|操作数に上限を設け、W=1 の継続 p95 を25 ms、並行時250 ms として実測。初回費用と公開は別報告。|外付けでの未達と大きな最大値があり、単一環境から製品 SLO に昇格させない。別 FS・実データ・長時間の並行負荷で再評価する。|
