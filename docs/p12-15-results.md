# P12〜P15 統合結果

基準はローカルP11 `a1ef18c`、統合試験版 `f1bc874`。実装は[回収](p12.md) `83d9e14`、[通信](p13.md) `29297e2`、[識別子](p14.md) `facd4d3`、[記録](p15.md) `1c8bca1`。`1c8bca1` から統合試験版までRust・依存・計測用exampleに差分なし。事前基準は[実装前の計画](p12-15-plan.md)。以下の計測は外部サーバーではなく、合成データを使った同一Mac上の独立DB・実プロセスによるもの。実DBへの移行、外部公開、常駐化、配備はしていない。

## 判定

- **機能**：4項目をcoreとCLIに追加。fmt、全ターゲット・全featureのClippy（警告をエラー化）、追加・変更したPythonツールのRuffと書式検査に合格。debug/release各108成功、失敗0、通常時に除外する大規模試験1件もreleaseで別途成功。40万パス、844,469物体、一覧58,268,469 B、bundle 197,036,112 B。送出7.68秒、受信8.43秒、中断・再開同期21.76秒。旧版と新版の復元を検査。
- **容量**：新レイアウトの試験DB内で回収前→後のファイル長・割当とも3,051,520→2,228,224 B（約27%減）、終了後のWAL/SHMは0。検査キャッシュ8,449→0件、物体データ820,102 B不変。計画24.58 ms、実行50.00 ms。別DBへ復元し4千本文を照合。再検査でキャッシュは復活する（再提出45.1 ms、次5.7 ms）。P12単体段階と物理量が違うのはP15の新規ストア構成も使ったため。**古い版を期限で永久削除する機能ではない**。
- **通信・来歴**：相互認証・相手証明書固定・権限不足拒否、検査済み物体による再開、再送時の一意な受理票を確認。TLS込み送受合計は部分取得5,182 B、ID証明6,581 B（本文0件）、無関係な1 MiBも含む全体取得は初回6,181 B＋再開1,060,288 B、完了後再送6,021 B。送信側で必要な2本文中の後者を欠損させ実際のEOFを発生させた場合も、最初の1件のみ残り、コミットは未公開。修復後に不足1件で再開。TLSエンドポイントは協働者向けで公開インターネット向けの運用試験ではない。
- **性能**：初回の主判定と27条件・初回悪化3条件の追試は[P15](p15.md)。統合試験版でも同じバイナリ対で別に7対再測定。4万件、2変更、16並列、各41回。両版とも4,592件全て成功し、7/7対で継続p50と処理量が同時改善。試行中央値で継続p50 7,681→4,039 µs、p95 12,598→6,255 µs、処理量1,911→3,291件/s。**対ごとの変化率の中央値**ではそれぞれ48.05%短縮、50.36%短縮、75.42%増加。事前基準を満たした。初回p50・p95の短縮率は9.22%・3.84%。全条件での初回改善や既存DBの自動高速化は保証しない。主・追加・追試・最終の32,480要求の生記録を再集計し各要求のxSyncあり、未完了・失敗0、測定バイナリの一致を確認。

## 通し試験の照合範囲

`tools/p12_15_flow.py` は空の共有先・A・B・識別照会用・復元用の5ストアを一時作成する。AとBはパス指定で取得し、Aは実行ファイル移動と本文変更・amend、Bは同じ行の別案と新規ファイルを記録する。Bの途中停止と再開、受理・検証・採用後に、Aを同じ短い要求名で受信・受理する。両端末は無関係な1 MiBを取得しない。共有先で三者の版・対立パスを照合し、回答後に検証を失敗させて古い成功証拠が使えないこと、修正・再検証・採用、回収後も受理票と採用結果を再送できることを確認する。

その後は作業端末に依存せず、共有先から新しいDBにTLSで完全取得する。中断再開後もmainは勝手に動かない。書き込んだバイト列・明示操作・生成点から期待値を別途組み立て、初期版、基点、編集前のA、編集後のA、B、二親の解決版、修正版の全7版を復元し、219エントリ全てのパス集合・本文・実行属性・ファイルID、物理親の順序・操作名・後継関係を照合した。初期の試験器が操作IDを重複利用した失敗、対立の説明文字列を票IDに渡した失敗も `flow1.txt`・`flow2.txt` として保持し、別の操作IDと `details` の票IDを使うよう修正した。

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

`target/p12-15/f1bc874/`：`fmt.txt`、`clippy.txt`、`ruff*.txt`、`debug.txt`、`release.txt`、`400k.txt`、`build.txt`、`p12_capacity.txt`、`p13_network.txt`、`p12_15_flow.txt`、`sha.json`、`main/{versions,pairs}.json`、`main.txt`、`check.txt`。元の性能比較は上位の `main1`、`grid1`、`follow1`、互換確認は `v2-compat.txt`。
