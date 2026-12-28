# P12〜P15 統合結果

基準はローカルP11 `a1ef18c`、最終統合試験版 `30150f6`。実装は[回収](p12.md) `83d9e14`、[通信](p13.md) `29297e2`、[識別子](p14.md) `facd4d3`、[記録](p15.md) `1c8bca1`。初回の統合試験版 `f1bc874` からの追加変更はP14の同一性判定・共通祖先処理とその試験・文書。性能の事前判定条件、記録処理、依存、計測用exampleに変更はない。事前基準は[実装前の計画](p12-15-plan.md)。以下の計測は外部サーバーではなく、合成データを使った同一Mac上の独立DB・実プロセスによるもの。実DBへの移行、外部公開、常駐化、配備はしていない。

## 独立監査の指摘と修正

初回版では、片側が `b` を削除して `a` を `b` に移動し、もう一方が別ファイルだけを変更した場合に `b` が新たなIDになった。`target/p12-15/audit-move-before.txt` で修正前の不一致を再現した。`30150f6` では `src/integrate.rs` の一意な共通祖先判定を `src/identity.rs` からも使い、両親のIDが異なる場合に祖先のID・内容・属性と照合する。片側だけが置き換わり、その結果を統合したなら変更側のIDを引き継ぐ。両側で独立に再作成した場合は新しい統合IDのままにする。

`tests/identity.rs` の `one_sided_move_over_old_name_and_recreation_survive_merge_and_transport` は親の順を両方向にし、既存名への移動、同内容・異内容の再作成、amend、部分証明、同期、GC、bundle復元後を照合する。`two_independent_recreations_do_not_inherit_the_retired_base_id` は両側の再作成との区別を検査。実TLSの通し試験でも既存名への移動と同一バイトの再作成を追加し、両方の祖先と生成点を検査した。

## 判定

- **機能**：4項目をcoreとCLIに追加。fmt、全ターゲット・全featureのClippy（警告をエラー化）、追加・変更したPythonツールのRuffと書式検査に合格。debug/release各110成功、失敗0、通常時に除外する大規模試験1件もreleaseで別途成功。40万パス、844,469物体、一覧58,268,469 B、bundle 197,036,112 B。送出7.58秒、受信9.20秒、中断・再開同期23.06秒。旧版と新版の復元を検査。
- **容量**：新レイアウトの試験DB内で回収前→後のファイル長・割当とも3,051,520→2,228,224 B（約27%減）、終了後のWAL/SHMは0。検査キャッシュ8,449→0件、物体データ820,102 B不変。計画23.63 ms、実行50.91 ms。別DBへ復元し4千本文を照合。再検査でキャッシュは復活する（再提出46.6 ms、次5.6 ms）。P12単体段階と物理量が違うのはP15の新規ストア構成も使ったため。**古い版を期限で永久削除する機能ではない**。
- **通信・来歴**：相互認証・相手証明書固定・権限不足拒否、検査済み物体による再開、再送時の一意な受理票を確認。TLS込み送受合計は部分取得5,180 B、ID証明6,583 B（本文0件）、無関係な1 MiBも含む全体取得は初回6,451 B＋再開1,060,018 B、完了後再送6,022 B。送信側で必要な2本文中の後者を欠損させ実際のEOFを発生させた場合も、最初の1件のみ残り、コミットは未公開。修復後に不足1件で再開。TLSエンドポイントは協働者向けで公開インターネット向けの運用試験ではない。
- **性能**：初回の主判定と27条件・初回悪化3条件の追試は[P15](p15.md)。修正後の統合試験版をP11と別に7対再測定。4万件、2変更、16並列、各41回。両版とも4,592件全て成功し、7/7対で継続p50と処理量が同時改善。試行中央値で継続p50 6,245→3,810 µs、p95 12,765→7,077 µs、処理量2,084→3,292件/s。**対ごとの変化率の中央値**ではそれぞれ36.27%短縮、48.28%短縮、57.68%増加。事前基準を満たした。初回p50・p95の短縮率は11.35%・2.49%。全条件での初回改善や既存DBの自動高速化は保証しない。最終9,184要求の生記録を再集計し各要求のxSyncあり、未完了・失敗0、バイナリと計測記録のハッシュ一致を確認した。27条件・初回悪化条件の追加測定は記録実装版の結果であり、今回の来歴修正後は主条件だけを再測定した。

## 通し試験の照合範囲

`tools/p12_15_flow.py` は空の共有先・A・B・識別照会用・復元用の5ストアを一時作成する。AとBはパス指定で取得し、Aは実行ファイル移動と本文変更・amend、Bは同じ行の別案と新規ファイルを記録する。Bの途中停止と再開、受理・検証・採用後に、Aを同じ短い要求名で受信・受理する。両端末は無関係な1 MiBを取得しない。共有先で三者の版・対立パスを照合し、回答後に検証を失敗させて古い成功証拠が使えないこと、修正・再検証・採用、回収後も受理票と採用結果を再送できることを確認する。

その後は作業端末に依存せず、共有先から新しいDBにTLSで完全取得する。中断再開後もmainは勝手に動かない。書き込んだバイト列・明示操作・生成点から期待値を別途組み立て、初期版、基点、Aの削除版、移動・再作成したA、amend後のA、B、二親の解決版、修正版の全8版を復元し、263エントリ全てのパス集合・本文・実行属性・ファイルID、物理親の順序・操作名・後継関係を照合した。初期の試験器が操作IDを重複利用した失敗、対立の説明文字列を票IDに渡した失敗も `flow1.txt`・`flow2.txt` として保持し、別の操作IDと `details` の票IDを使うよう修正した。

## 再現とローカル証跡

Rust・Cビルド環境、Python 3、OpenSSL CLI、Ruffが必要。Cargoの依存はロック済み（rustls、AWS-LC等を追加）。ここではキャッシュからオフラインでビルドした。各試験で作った作業用ディレクトリ・秘密鍵・DBは保持しない。計測の生ログはコミットせず `target/p12-15/` に置く。

```sh
mkdir -p target/p12-15
export TMPDIR="$PWD/target/p12-15"
cargo fmt --all -- --check
cargo clippy --locked --offline --all-targets --all-features -- -D warnings
ruff check --no-cache tools/{p12_capacity,p13_network,p15_pairs,p12_15_flow}.py
ruff format --no-cache --check tools/{p12_capacity,p13_network,p15_pairs,p12_15_flow}.py
cargo test --locked --offline --no-fail-fast
cargo test --release --locked --offline --no-fail-fast
cargo test --release --locked --offline --test large_transfer large_bundle_and_batched_delta_resume -- --ignored --exact --nocapture
cargo build --release --locked --offline --bin tabula-rasa --example p9_record
python3 -B tools/p12_capacity.py target/release/tabula-rasa
python3 -B tools/p13_network.py target/release/tabula-rasa
python3 -B tools/p12_15_flow.py target/release/tabula-rasa
# P11の計測バイナリを事前に保存してから。出力先は新規ディレクトリ。
python3 -B tools/p15_pairs.py main target/p12-15/repeat
```

`target/p12-15/30150f6/`（修正前の結果は `f1bc874/` に区別して保管）：`fmt.txt`、`clippy.txt`、`ruff*.txt`、`debug.txt`、`release.txt`、`400k.txt`、`build.txt`、`p12_capacity.txt`、`p13_network.txt`、`p12_15_flow.txt`、`sha.json`、`main/{versions,pairs}.json`、`main.txt`、`check.txt`。元の性能比較は上位の `main1`、`grid1`、`follow1`、互換確認は `v2-compat.txt`。
