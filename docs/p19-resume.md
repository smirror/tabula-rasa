# 不足した証拠だけを補い、同じ提出を再開する

`9dfc016` の完了監査で、基点や証拠が足りないときに正当な利用者も処理を再開できることの証明が不足していた。旧版で、未着版の提出は一律拒否、未着の基点からの送信は接続終了になり、補う対象が分からないことを再現した。`e4ad150` → `f06ba4b` → `3aaa3ac` で通常core、CLIと常駐側を修正した。以下の `R` は `target/p19/resume`。外部公開・既存DBへの操作はない。

## 契約と使い方

1. `src/integrate.rs`・`src/queue.rs`：履歴を読めた上で共通基点がない `disjoint histories`、最良共通基点が複数の `ambiguous merge base`、読めない入力がある場合を区別する。前二者に恣意的な基点を選ばず、追加取得を促さない。未着の先行元票は従来どおり `waiting` の対象であり、物体不足ではない。
2. `src/gap.rs`・`src/store.rs`・`src/sync.rs`：物体の未着を型で伝える。間違った種別、壊れた内容、上限超過、矛盾した書換え、入力違反を未着扱いしない。索引は欠けた接頭辞、本文は該当パス、版と書換え証拠は必要な識別子を示す。複数欠けていても、当該操作が実際に必要としたものを一度に一つ返す。比較中に深い依存をたどり直す場合も、元の種別とIDが同じ場合に限る。
3. `src/hub.rs`・`src/sync/net{.rs,/service.rs}`：受理、比較、検査、公開または送信基点の照合を進められない場合、操作の権限に加えて読取権のある利用者にだけ `Need` を返す。本人の `inspect` と運用者の `select`/`prepare` はそれぞれ従来の所有・権限条件を通す。応答直前にも現在の設定改訂を照合する。拒否や権限外の要求に内部エラーや不足物の詳細を返さない。
4. CLIは成功を装わず**非ゼロ終了**し、`Error: hub needs ` の後にJSONを出す。`operation` は `submit` / `push-base` / `compare` / `check` / `publish`、`boundary` は当該照合の対象版、`kind` は `commit` / `node` / `blob` / `rewrite-intent`、`object` は不足ID。`version` と `prefix` は版と索引接頭辞または本文パス。版そのものなどパスを持たない証拠ではnull。送信と採用を自動で実行する指令ではない。

例：通常の `remote` に[接続と認証引数](p16-service.md)を付けたものを `client`、同様の運用者を `operator` とする。Aから派生したBの後にCを作っており、受信者がBを持たない場合：

```sh
client push "$B" "$C" second         # 失敗: push-base。受理・公開なし
client push "$A" "$B" first          # 完全な既知の基点から、不足する系列だけ
client hub submit "$B" job           # 未着で失敗していたら同一の要求を再送
client push "$B" "$C" second         # 先ほどと同じ基点・先端・要求名
client hub submit "$C" next --after hub/a/job
operator hub prepare                   # included と candidate を確認
operator hub check "$candidate"       # 共有先の規則、成功結果から proof を得る
operator hub publish "$proof" publish
client hub status job
client hub status next
```

`push` は差分の記述を送り、受信者が持っていない必要本文だけを要求する。索引は検証して再構成する。対応する系列を持つ許可済み端末が補う。すでに受理した票は重複登録せず、拒否時の作業ファイルや先端を変更しない。両側の不足を自動で同一人物の責任にしない。補完後も競合の回答、現在の規則による検査、権限・完全性・世代を照合した採用が必要。唯一の保有端末が失われたデータを復元できることは意味しない。

## 不足・一致・矛盾と再開を通した結果

`tools/p19_resume.py` は**新規の合成ストアだけ**で実行。欠損組立ては新規行の挿入、または停止中の元DBを別に保ったまま、新規の複製へ対象物と完全性証明を入れない方法。補完そのものは認証済みCLI。全ケースで異なるCA・DBを使い、通常版 `R/normal3.json` と計測版 `R/trials3.json` 各8ケースで時間以外の集計は一致。各版で非開示の拒否36件、受理16件、検証済み公開11回。意図した拒否と不足以外の失敗なし。

| 欠損 | 通知・回復 | 転送本文（1試行） |
|---|---|---:|
| commit / node / blob / rewrite-intent | 未着版、`dir` の索引、`dir/x` の本文、書換えの対応証拠を各々アドレスまで照合。提出と基点不足の両方を検査し、再起動後に補完。元票は要求の再送で同一、別内容なら拒否。2版を採用後に復元 | 各3＋3 B |
| move-node | 移動先の `dir` の索引不足を親と取り違えない。同一本文の移動と次の変更を復元 | 0＋3 B |
| left-blob / right-blob | 元票所有者の `inspect` と運用者の `select`・`prepare` の3回とも、実際に欠けた側の版と `x` を通知。別主体の照会・選択は非開示。補完後、同じ元票の再送、両案提示・回答、検証、採用、両案と採用版の復元 | 各1 B |
| two-blob | 右の `x` と左の `z` がともに欠ける。比較では `x` のみ。回答と検証後、完全性を要する公開で `z` を通知して先端と未採用状態を維持。別の端末が `z` を補完後、再検証・採用。両案と採用結果を復元 | 1＋9 B |

`gap::tests::complete_dags_and_incomplete_inputs_are_distinct` は通常比較と全索引参照で、唯一の基点・2基点・共通点なし・未知の版を照合。どの場合も無断で先端は変わらない。

## 独立レビューと再現

Reviewer `fa402f02-0b48-48c`（Review missing evidence resumption、静的レビュー・完了）。`e4ad150` への指摘は移動時・比較時の位置情報欠落、計測版の診断行、本人照会試験の不足。`f06ba4b` の再確認でこれらを是正した一方、複数欠損では先に検出した無関係な物体を返し得ると指摘。実際に `two-blob` で `z` が先に返ったことを確認し、比較読取時の版とパスを保持するよう修正した。`3aaa3acfe3c01afc70092e659a1309ce1450e9e2` の再レビューで “Prior multiple-gap finding resolved”。静的確認と主担当の実行結果は別。以前の[監査追試・独立担当記録](p19-audit.md)も維持する。

verifier `b79e9d48-aaed-408`（Verify resumed adoption results、完了）が `3aaa3ac` の8ケース、36件の非開示、公開回数、再合成・遠隔採用の集計を独立照合した。集計だけでは確認できなかった混在試験は、14ファイルの元票別時刻から主担当が再計算した `R/w16-check.json` を追加し、再検算で7/7対短縮、比0.7187、締切内98→112件と一致した。検算担当は14ファイルの全行を再読したわけではない。両担当の終了記録照合は `R/independent-reviews.json`。

```sh
# 新しい出力先で実行
R=target/p19/new-resume; mkdir "$R"
cargo test --lib --offline --locked gap::
cargo build --release --locked --offline --bin tabula-rasa --example p16_batch --example p9_record
cp target/release/tabula-rasa "$R/normal3"
cargo build --release --locked --offline --features hub-trials --bin tabula-rasa
cp target/release/tabula-rasa "$R/trials3"
for v in normal3 trials3; do python3 -B tools/p19_resume.py "$R/$v" >"$R/$v.json"; done
python3 -B tools/p19_frames.py "$R/trials3" "$R/frames"
for k in p19_restore p19_events p18_scope; do python3 -B "tools/$k.py" "$R/normal3" >"$R/$k.jsonl"; done
TABULA_TRIAL_STATS=1 python3 -B tools/p18_faults.py "$R/trials3" >"$R/p18_faults.jsonl"
```

## 最終版の代表再測定

通常版／計測版SHA-256の先頭14桁 `bedaec1cc02bbb` / `411b581bea4e22`。以前の試行は保持し、[再合成](p16-reuse.md)・[遠隔回答](p17-results.md)・[混在と記録](p19-results.md) の同じコマンドで現行版を上のバイナリに指定。追試のために基準は変更していない。

- `R/retry/report.json`：再合成3515→517 µs、対比0.148、12/12短縮。失効統合コミット＋索引7620→0 B、再合成VFS書込比0.094、再合成から採用までの3区間比0.427。独立p50/p95の比は最大1.024。
- `R/latency/report.json`：初期遠隔→現行の照会から検証済み採用131.27→80.07 ms、対比0.611、12/12短縮。回答開始からの比0.512、結果照会込み0.677。ローカル比0.987。固定回答の再生と判断待ちは別。
- `R/16-*.json` と `R/mixed-summary.json`：W16全体p95は1314.70→941.98 ms、比0.719、7/7短縮。1100 ms以内98→112/112、最終は両方112/112採用。独立p50/p95比1.025/1.018。`target/p19/record-resume/report.json` のW16記録9対は初回p50/p95比0.987/1.084、継続0.982/0.952、処理量1.023。許容内。
- `R/{fmt3,clippy3,ruff3}.txt` 成功、`R/{debug3,release3}.txt` 各134成功0失敗1 ignored。`R/frames` 11ケース807フレーム一致・陰性対照82件拒否、`R/p19_events.jsonl` 6票70イベント、`R/p18_scope.jsonl` 2ケース、`R/p18_faults.jsonl` 停止7回・処理途中の改訂3回、`R/p19_restore.jsonl` 切離し後の11版53項目・3元票の復元再照合。448波の長期結果は[原測定](p19-results.md)のままで終盤の遅延は未解消。別実機、WAN、人間の判断待ち、電源断、既定でignoredの40万パス転送は未検証。
