# 候補を読み取れないときの証拠失効と、確定応答の再送

## `d2801d0` → `c5b439c`：旧形式の失効記録から常駐サービスで再検証する

**試行番号のない失効記録は、次の検証を永久に拒否する理由にはならない。** 旧版が未検証の候補の欠損を記録すると、`hub_attempts` に `incomplete=1, attempt=NULL, proof=NULL` が残る。`d2801d0` ではローカルだけがこの範囲を確定していた。常駐サービスでは試行番号が進んでも、証拠保存時の `require_intact_attempt` が新しい試行まで拒否した。

`c5b439c` の `src/integrate.rs::start_check` は接続種別を問わず、試行 `N` を開始する即時トランザクションで、同じ候補の上記3条件を満たす行だけに `N-1` を記録する。`incomplete` は解除せず、既知の試行や他の候補には触れない。新規成功の管理登録には引き続き保存時と登録時の試行・失効判定が必要。同一試行で確定した失効は解除できない。形式移行は行わない。

### 再現・修正後の照合

`L=target/p19/legacy-tls-v1`。`L/build.json` に版と実行ファイルのハッシュを保存した。`tools/p19_local_marker.py` は旧版 `target/p19/correction-proof/normal` で合成ストアを作成し、停止中に候補だけを欠いた複製を作る。旧サービスで欠損を検出・同じ候補を再選択し、番号も証拠もない失効行を確認してから実行ファイルを切り替える。試験側がその行を書き直すことはない。

| 証跡 | 観測 |
|---|---|
| `L/reproduce-{check,settle}.out`、`L/red-marker.out` | `d2801d0` の通常版（`target/p19/same-attempt-v1/normal`、`--managed check` または `--managed settle` に `--before`）は同一ホスト実TLSで初回も再起動後も拒否。試行1・2とも失効番号はNULL、採用なし。修正前の単体試験もNULLのまま失敗した。いずれも合格数には含めない。 |
| `L/unit-marker.out`、`L/marker.out` | 管理接続が試行2を開始した直後、別接続から失効範囲が NULL→1、0→0、1→1 であること、試行1の証拠で採用できないことを確認。旧形式からのローカルCLI新規検証・採用・復元も成功。 |
| `L/{normal,trials}-{check,settle}.out` | 通常版・計測版の実TLS各2経路。無権限・未知IDの拒否と、同じパスを変更した別候補の検証成功は対象の失効行を変えない。対象は初回の新規検証で `(attempt,incomplete)=(1,0)`。`check` だけでは採用せず、再起動後に `publish` とその再送を実施。`settle` は採用後に再起動して再送した。どちらも一度だけ採用し、別候補の受付票・証拠を保持。別DBに取得した旧版と採用版を毎回監査・復元し本文を照合した。 |
| `L/races.out`、`L/{before-cli,cli,before-tls,tls,trials-tls,fence}.out` | 下記の同一試行競合2条件、通常CLI各10条件、実TLS各8条件、並行書込・ローカル再検証の結果は `same-attempt-v1` と一致。欠損・破損を観測した試行2は復元後も `(2,1)`、旧証拠での検証省略・採用なし。新規試行3でのみ採用し各2版を復元。 |

`L/verified.json` は修正版35工程と起点比較2工程。fmt・Ruff・Clippy（警告禁止）、全機能・全ターゲットのdebug/release各139成功・0失敗・1 ignored、単体・通常CLI・実TLS、P12〜P19の既存14スイートを照合。`L/settle-2.out` と `L/trials-settle-replay.out` は各4応答喪失、8/8再送成功、対照44拒否、16版復元。`L/p19_restore.out` は11版53項目3票。

### 代表性能と除外記録

- `target/p19/legacy-tls-main/checked.json`：再合成3574→565.5 µs（対比中央値0.162、12/12短縮）、失効7620→0 B、書込比0.098、合計比0.467、独立p50/p95比最大1.027/1.028。競合照会から検証済み採用137.95→84.47 ms（比0.615、12/12短縮）、確認込み0.679、回答後0.511、ローカル1.008。48件の開始負荷最大6.908未満。
- `target/p19/legacy-tls-waves2/checked.json`：W16混在p95は1364.55→983.15 ms（比0.726、7/7短縮）、1100 ms内の中央値14→16、計98→112/112件、両側とも最終112/112採用・保留0、全試行切離し復元。独立p50/p95比1.001/1.002、CLI重なり最小19.784 ms。先行 `legacy-tls-waves/16-0-fast.err` は重なり −2562 µs で打切り。欠けた対を補充せず、別出力で全7対をやり直した。
- 記録は再測定ではない。`L/record-reuse.json`：`c5b439c` から再ビルドした `p9_record` と対照の両方が `d2801d0` 測定時と同一バイナリ（SHA-256一致）。`target/p19/same-attempt-rec-record/report.json` の原本ハッシュ、資源37件、W1/16各9対を再照合。W16初回p50/p95比1.107/1.034、継続1.063/1.044、処理量比0.949で既定範囲内。
- `L/guard.jsonl`・`L/summary.json`：274標本中、実行可271件（準備含む、1分負荷最大13.833未満、空き最小135268794368 B）。14以上の3件でdebug・通常版再送・修正候補試験を停止。中断分は除き、条件回復後の `debug-2.out`、`settle-2.out`、`p19_correction_gap-2.out` を使用した。整形前の差分検出も合格には含めない。主計測は直列。試験プロセス、一時領域、DB・鍵の残存なし。別実機・WAN・長期試験の限界は末尾のとおり。

## `48cdd3d` → `d2801d0`：同一試行の並行失効に対する登録・保存フェンス

`src/closed.rs` で `VERIFIED` を保存した後、`src/hub.rs::verify_managed` が管理証拠を登録するまでの間に別要求の `managed_read` が候補読取失敗を観測すると、同じ試行番号のまま `hub_attempts.incomplete=1` が確定する。従来は登録側が `check_attempt`（試行番号一致）だけを確認していたため、先行要求が同じ試行を `incomplete=0` に戻せた。

- `src/hub.rs::verify_managed` の登録トランザクション内で `require_intact_attempt` を確認し、`hub_attempts` の `ON CONFLICT DO UPDATE` にも `WHERE hub_attempts.incomplete=0 OR (hub_attempts.attempt IS NOT NULL AND hub_attempts.attempt<excluded.attempt)` と更新件数確認を課した。`src/closed.rs::verify_rule` の保存と `src/integrate.rs::verify_inputs` でも書込ロック内で `require_intact_attempt` を確認する。あわせて `tools/p19_remeasure.py` の Ruff 指摘（E713）を修正した。
- `S=target/p19/same-attempt-v1`（`S/build.json`：core `d2801d0`、`normal` `426bbbd7abbe53`、`trials` `b6e64f96b0dbe4`）。`tools/p19_opaque_gap.py S/trials --same-attempt-races`（`S/races.out`）で、計測版の `before-register-proof`（`VERIFIED` コミット済み・管理登録前）に先行 `check` を止め、候補の欠損（`register-race-missing`）と破損（`register-race-corrupt`）を別接続の非閲覧検証者に実TLSで観測させて `(attempt,incomplete)=(2,1)` を確定し、候補を復元してから先行 `check` を再開した。両条件とも先行要求は拒否されて `(2,1)` と `hub_proofs` 未登録を維持し、試行1・試行2の証拠による検証省略・採用はいずれも拒否、試行3の新規検証のみ `(3,0)` で採用・切離し2版復元に成功した。
- `S/verified.json` の全32工程（`fmt`、`ruff`、`ruff-format`、`clippy -D warnings`、単体2件、debug/release 各138成功・0失敗・1 ignored、上記競合2条件、通常CLI・実TLS新旧、`fence`、`marker`、`settle`、既存P12〜P19回帰14スイート）が負荷中断なしで全通過。
- 代表性能も `d2801d0` で直列に新規再測定（`target/p19/same-attempt-{main,waves,rec}`、各 `checked.json` と `S/summary.json`）：
  - **再合成**（`same-attempt-main/retry/report.json`）：失効7620→0 B、再合成3933.5→581.5 µs（比0.146、12/12短縮）、書込比0.107、合計比0.425、独立p50/p95比最大1.022。
  - **競合採用**（`same-attempt-main/latency/report.json`）：照会→検証済み採用139.71→84.70 ms（比0.609、12/12短縮）、確認込み比0.675、回答後比0.514、ローカル22.22→22.82 ms（比1.041）。48件の `start_resources` は1分負荷最大11.184、空き最小140213813248 B。
  - **W16混在**（`same-attempt-waves/mixed-summary.json`）：全体p95は1361.84→993.79 ms（比0.716、7/7短縮）、締切1100 ms内は中央値14→16・計98→112/112件、最終両側112/112採用・保留0、毎秒11.59→16.07件、独立p50/p95比0.951/0.951、CLI重なり最小16.141 ms、全試行切離し復元。
  - **記録**（`same-attempt-rec-record/report.json`、`same-attempt-rec/record16.json`）：W16の9対で初回p50/p95比1.107/1.034、継続1.063/1.044、処理量比0.949で全て既定閾値内。
- 資源標本 `S/guard.jsonl` の176件すべてで1分負荷最大12.370未満（上限14）、空き最小139300851712 B（上限10 GiB超）、残存プロセス・一時領域0。

## `e6b3b50` → `1e0959d`：欠損・破損に共通する規則

**候補を元どおりに直しても、検証の成功は復活しない。** 読取に失敗した試行までを失効させる。新しい検証の成功、採用済み操作への同一応答、閲覧を許された人への不足通知はそれぞれ別の判断である。

- ローカルの `verify_inputs` と `verify_rule` は `begin_verification` で `start_check` を確定してから候補を読む。旧証拠を使う採用・再利用・再合成が最初に読取失敗を観測する場合も、`proof_candidate` が書込ロック内で証拠の試行番号が現在と一致するときだけ番号を進める。
- 常駐サービスでは認可・登録確認と物体読取を区別した。`managed_read` は `EvidenceRead` で識別した物体読取失敗を、欠損だけでなく整合性不一致でも、観測した即時トランザクション内で `hub_attempts.incomplete=1` として確定する。古い管理証拠の番号と現在のローカル試行が異なる場合は旧証拠を新しい番号に付け替えない。検証省略のヒントにも同じ処理を使う。純粋な欠損で対象・世代・閲覧権がそろう場合だけ `Need`、破損は通常拒否。未知の対象や権限拒否で他の試行を失効させない。

### 比較結果

`A=target/p19/attempt-v1`。旧版は `D/normal4`（`e6b3b50` は `1bfef1a` から文書差分のみ）、修正版は `A/normal` と `A/trials`。`A/build.json` に版と実行ファイルのハッシュを保存。合成ストアの別コピーだけで候補を除外、または同じIDの格納本文を不一致にし、元の行だけを戻した。試行・先端・受付票は巻き戻していない。

| 証跡 | 観測 |
|---|---|
| `A/unit.txt` | 2検証入口、採用、再利用、再合成 × 欠損・破損。試行1→2で失効し、3での新規成功後に採用。 |
| `A/{before,normal}-cli2.json` | 通常CLI各10条件。両入口の欠損・破損4件とも旧版は試行1に留まり、復元後に別候補で検証省略・元候補で旧証拠採用。修正版は試行2となり両方とも4→0件。新規検証後のみ採用。正常・別候補・未知IDも照合し、別DBで各20版を復元。 |
| `A/{before,normal,trials}-tls.json` | 同一ホスト実TLS各8条件。破損の検証（閲覧可・不可）、採用、再合成で通常拒否。旧版の `(attempt,incomplete)=(1,0)` が修正版では `(1,1)`、旧証拠の検証省略・採用とも4→0件。閲覧可の欠損だけ不足通知。未知・無権限・候補IDを証拠として指定した3対照は正当な証拠を維持。各16版を切離し復元。 |
| `A/{normal,trials}-{opaque_gap,correction_gap,marker,settle_replay}.json`、`A/fence.json` | 下記の非開示・修正・旧形式・並行書込の回帰を再確認。各版で `settle` 確定応答喪失4件から8/8再送成功、対照44拒否、16版復元。上の実TLS試験で `publish` 同一要求も照合。 |

再現は `python3 -B tools/p19_candidate_read.py BINARY`、`python3 -B tools/p19_opaque_gap.py BINARY --candidate-reads`。旧版には `--before` を付ける（旧不具合の再現を期待する指定であり合格扱いしない）。

### 回帰照合（`1e0959d`）

`A/{fmt,clippy,ruff2,debug,release}.txt`：fmt、Clippy全機能・全ターゲット警告禁止、Ruff成功。debug/releaseの全機能・全ターゲット各137成功、0失敗、1 ignored。`A/ruff.txt` は新しい試験の辞書記法の指摘で、記法修正後に再検査。`A/p12_15_flow.jsonl` は独立モデルの8版263項目で本文・モード・親・操作・ファイルIDが一致。`A/p18_{scope,faults}.jsonl` は停止7回、処理中の改訂3回を含む。`A/p19_restore.jsonl` は11版53項目3票。`A/p19_{managed_gap,retry_gap,offline_failure,failed_answer}.jsonl` は7・13・8・6条件。負荷による中断 `A/before-cli.err` と `A/p19_read_resume.err` は合格に含めない。

`A/p19_{read_resume,multi_gap,answer_gap,resume}-2.jsonl` で9・13・12・8条件を完走。`target/p19/attempt-main` は再合成・競合採用の12対ずつを完走したが混在中に負荷停止（`A/main.err`）。`target/p19/attempt-recording-record/report.json` のW16継続p95比 **1.118446** は回帰。完走と合格を区別し、この9対は次の測定に混ぜていない。

### 最終版 `448960a`：記録回帰への対処と再測定

[再照合条件](p19-attempt-recheck.md)のとおり `src/record.rs` の高速記録で、確定済みのパッチから決まるコミットを準備段階で直列化しIDを計算する。準備時間に含め、ファイルの再読取を省かない。書込ロック下で再送・先端・完全性世代を再確認し、本文・索引・コミットの順で同じ重複照合付きINSERT文を使う。先端と操作結果も同じトランザクションで記録する。通常の二段階記録も同じコミット生成関数を使うが、スナップショットの作成は従来どおりロック内。

`V=target/p19/attempt-v2`。`V/build.json` が実行版、`V/unit.txt` で記録の6試験、`V/{fmt,clippy,ruff,debug,release}.txt` で上記と同じ検査に成功（debug/release各137成功、0失敗、1 ignored）。`V/cli.json` と `V/{tls,trials-tls}.json` は `A` の修正版と全行一致。`V/{settle,trials-settle,managed,restore,fence,marker}.json` と `V/p12_15_flow.jsonl`、`V/p18_{scope,faults}.jsonl`、`V/p19_{retry_gap,offline_failure,failed_answer,read_resume,multi_gap,answer_gap,resume,opaque_gap,correction_gap}.jsonl` を再実行。上記各条件に成功し、切離し11版53項目3票、独立モデル8版263項目も再照合した。

次表のパスは `target/p19/` から。時間は各側の中央値、比は各対の比の中央値。`V/check.py` で原データを再集計し、出力ディレクトリごとに `checked.json` を保存した。

| 条件・原本 | 判定 |
|---|---|
| `attempt-final/retry/report.json` | 失効コミット＋索引7620→0 B、再合成3790.5→574.5 µs（比0.154、12/12短縮）。再合成VFS書込比0.105、再合成＋再検証＋採用比0.465。独立p50/p95比最大1.029。 |
| `attempt-final/latency/report.json`（参考値・判定対象外） | 競合照会→検証済み採用146.00→88.82 ms（比0.605、12/12短縮）。回答後0.501、確認込み0.669、共有先ローカル0.969。次の混在開始前に負荷停止（`V/main.err`）。 |
| `attempt-waves/mixed-summary.json` | 別出力でW16全7対を先頭から測定。全体p95は1364.91→1005.71 ms（比0.737、7/7短縮）。締切1100 ms内は中央値14→16、計98→111件。最終両側112/112採用、保留0。毎秒11.71→15.91件。独立p50/p95比1.045/1.046。全14試行で16端末のCLI区間重なり最小28.605 ms、全件切離し復元。 |
| `attempt-second-record/report.json`、`attempt-second/record16.json` | W1/16各9対。W16初回p50/p95比0.944/0.992、継続1.060/1.078、処理量0.929。継続時間・処理量は基準より悪いが閾値内。保持時間p95比1.069、待ち時間p95比1.235。変更だけの効果とは断定できない。 |

再現は下記のビルド方法で両版を別名保存し、`tools/p19_remeasure.py` に新しい出力名と通常版・計測版の順で渡す。記録は `--phase record`、再合成・競合採用は `--phase retry --phase latency`、混在は `--phase mixed --isolated-submit`。1分負荷14未満、空き10 GiB超のときだけ順次実行する。以前のP15.5先行比較・長期試験は[最終照合](p155-p19-final.md)の当時の版の証跡であり、今回の版で再走したとはしない。末尾の未検証範囲は変わらない。

### 負荷と空き容量の監査追記

起動条件は **1分負荷14未満かつ空き10 GiB超**。従来の `guard` は論理CPU数を使っていた。この実行機では `os.cpu_count()`、`hw.logicalcpu`、`hw.logicalcpu_max` が全て14で、計測中の `attempt-second-record/report.json` にも14と記録されている。`430e9ea` でCPU数が多い環境でも上限を14に固定し、`P19_GUARD_LOG` 指定時に開始時刻・CPU数・上限・1分負荷・空きバイト・実行可否を記録するようにした。試験対象のRustコードは `448960a` のまま。

`G=target/p19/attempt-guard`。`G/resources.py` で原本を照合し、`G/existing.json` にハッシュと集計を保存した。以下は各起動前のガードに加えて残っている実測値で、終了時の標本を開始時の数値とは扱わない。

| 再利用する原本 | 標本数 | 1分負荷最大 | 空き最小（B） |
|---|---:|---:|---:|
| `attempt-final/retry/resources.jsonl` 各条件終了時 | 72 | 10.826未満 | 60991975424 |
| `attempt-second-record/report.json` 初期化・各起動前 | 37 | 12.059未満 | 61031346176 |
| `attempt-waves/16-*.json` の `marks` | 42 | 13.647未満 | 60725555200 |

`attempt-final/latency` は各実行前の負荷値が残らず、終了時には48件中15件が14以上だった。このため旧測定は参考値とし、今回の判定には使わない。`tools/p17_latency.py` は各fixtureの計時開始前に出力先の空きと負荷を確認し、`start_resources` に保存する。

`G/run.py` の再確認では、各工程の `guard.jsonl` と正常終了した工程だけの `pass.json`（コマンド・終了コード・出力ハッシュ）を分離した。`G/verified.json` の30工程すべてでコマンド・正常終了・出力ハッシュ・資源標本を照合した。通常CLI新旧・TLS新旧と計測版の候補読取結果は上記原本と一致。静的検査とdebug/release各137成功・0失敗・1 ignoredも再確認。`p19_read_resume` と `p19_multi_gap` の途中停止、開始前の負荷停止、監督プロセスの誤検出による計測前停止は除外した。中断した各工程は先頭から再実行した。

**競合採用の最終判定**：`G/measure.py 2` で `target/p19/guard-latency2/` に4系列各12件を一括で新規測定（計測時HEAD `38b797f`、対象Rust `448960a`）。`G/guard-latency2.exit.json` の終了コード0、`latency/version.json` の4本のハッシュ、各系列の試行0〜11を照合。`V/check.py` の `checked.json` と `latency/report.json` を `G/{crosscheck,paired}.py` で原本から再照合した。競合照会→検証済み採用は136.911→82.766 ms、対比中央値0.604732、12/12短縮。確認込み0.667185、回答後0.505900（各12/12短縮）、共有先ローカル1.028280（5/12短縮）で[既定基準](p17-plan.md)内。旧値との合算なし。

30工程の開始・内部確認99標本と競合48件の開始標本の計147件で負荷最大13.678711、空き最小59786907648 B。競合48件は終了時も含め負荷最大4.736未満。連続監視値ではない。`G/before-resume.json` と比較し `target/p19` 直下に予定外の追加なし、監督プロセス終了後にも試験プロセス・一時領域・鍵・DBの残存なしを確認した。

## 以前の結果：`783dcc0` → `1bfef1a`

[前の検査](p19-correction-gap.md)では修正前後の候補に対して正当な不足通知を確認した。`783dcc0` の監査の2点は、どちらも証拠物体の読取と採用権限を切り分ける問題だが、必要な処理は逆になる。

- **確定前**：正当な検証・採用操作で不足に遭遇したら、閲覧権がなくても旧証拠の利用を禁止する。物体を同じIDで再生成しても、再検証せず採用したり、その証拠で別候補の評価を省略したりできない。
- **確定後**：同じ主体・操作・元票の再送には、採用済みの事実を返す。検証をやり直したり、今の先端に再適用したりしない。新規採用の条件とは異なる。

`D=target/p19/replay-proof`。通常版と `hub-trials` 版の実TLS試験は合成入力・一時鍵・一時DB、同一ホストで1条件60秒未満。旧版は `target/p19/correction-proof/normal`。比較用の欠損は共有先を停止して別の使い捨てレプリカを作る際に指定物体だけを含めない。既存のストアは変更しない。

## 旧版での再現

`D/before1.json`：閲覧権のない1人だけが欠損を観測し、復旧前に他の運用者が欠損を確認しないようにした。検証時の候補欠損（再選択または原本補完）、採用時の候補欠損、採用時の証拠欠損の4条件で、旧証拠による別候補の検証省略と元候補の採用がいずれも成立した。失効すべき証拠が復活した失敗例であり、採用成功には数えない。

`D/before-settle1.json`：TLSの中身を解釈しない中継器で `settle` の応答を切断した。切断前に操作結果と元票の採用が同じトランザクションの結果として読めることを確認。再起動後と別の元票を採用して再起動した後に同じ操作を再送した。証拠・候補・両方の欠損時に計6回とも結果を取得できず、欠損なしの2回だけ取得できた。

## 実装と追加対照

`src/hub.rs` の `managed_read` は検証・採用・再合成の権限確認後、最初の物体読取と不足の記録を同一の即時トランザクションで行う。登録・改訂・試行・必要な世代を照合し、失効を確定してから閲覧権を調べる。長い検証や履歴走査の前にはロックを解放する。再合成の計算材料として使えることと、評価を省略できることを分離した。`src/integrate.rs` の条件付き採用、`src/closed.rs` の検証再利用でも書込ロック内でその試行が失効していないことを再確認する。

`settle` の再送では現在の読取・検証・採用権を確認し、`settle/` 専用の主体別要求キーの確定結果と、その元票の `submissions.adopted` を照合する。`select_one` が1票だけを選び、先端更新・その票への採用結果（先端IDと世代）・操作結果を原子的に記録するため、同じ仕事を含む別の操作から確定結果を取り出すことはできない。応答には当時の証拠IDを返すが、そのIDだけで新規採用する機能はない。

独立レビュー `d2912ad1-082b-4b4` は実装途中に、読取失敗から失効までの間に並行再選択が入り得る点と、候補単位の失効が新規ローカル検証まで拒否する点を指摘した。`D/beforegate` で再現（`D/intermediate.json`）。`observed-gap` は計測版限定の停止点で、欠損判明直後に別接続から書込を開始できないことを確認する。対象の旧試行までを失効させ、新しいローカル検証による採用・再利用は妨げない。

再レビューで、旧形式の未検証候補に対して `incomplete=1` だが試行番号がNULLの場合が残った。旧CLIでこの状態を作り、中間版 `D/normal2` で新しいローカル検証まで拒否されることを再現した（`D/marker-before2.json`）。ローカルの新試行開始時に、それ以前の番号までを失効対象として同じトランザクション内で確定するようにした。既存の証拠や番号がある行はこの処理で変更しない。旧版の元ストア移行や端末の権限追加はしていない。

## 最終結果

実装修正 `2e7f440`、記録回帰対策後の通常core・CLI `1bfef1a`。以下の `B` は `normal4` または `trials4`、数値は各版。`D/cross-check.json` で時間以外の各行の一致を確認した。

| 結果ファイル | 検査と結果 |
|---|---|
| `D/B-opaque_gap.json` | 7条件。失効対象4件すべてで以前の証拠による検証省略・採用とも4→0件。新規検証後だけ採用。検証権なし・未知IDの2件では正当な証拠を無効化できず、証拠がそろう残り1件は閲覧権のない検証担当者も検証できた。各2版、計14版を復元。 |
| `D/B-settle_replay.json` | 4条件すべてで確定後の応答を失わせ、再送8/8回で当時の証拠ID・先端・世代を取得。拒否0回。別票、未知票、無権限、別の運用者、別の要求キー、権限失効を含む44回の対照は情報を開示せず拒否。先端更新は各2回（対象票と次の提出）、計8回。二重採用なし。原本、両端末版、最終版の計16版を復元。 |
| `D/B-correction_gap.json` | 7条件、正当な通知21、非開示の拒否131、同じ元票で4件採用、13版復元。 |
| `D/marker-B.json`、`D/fence4.json` | 旧版の試行不明状態から新規検証・採用・復元に成功。計測版の停止点で並行書込を拒否し、再選択後の旧証拠の再利用・採用を拒否。別の対照で新規ローカル検証後の再利用と採用を確認。 |

`D/{fmt4b,clippy4b,debug-4,release-4,ruff,ruff-format}.txt`：fmt、全機能・全ターゲットのClippy（警告禁止）、Ruff合格。debug/release各136成功、0失敗、1 ignored。`D/p19_{managed_gap,retry_gap,offline_failure,failed_answer,read_resume,multi_gap,answer_gap}-4.jsonl` は7・13・8・6・9・13・12条件。`D/p18_{scope,faults}-4.jsonl` は複数失敗、停止7回・処理中改訂3回を含む。`D/p19_restore-4.jsonl` は切離し11版53項目3票。`D/p12_15_flow-4.jsonl` は独立モデルで8版263項目の本文・モード・親・操作・ファイルIDが一致したテキスト要約。`D/trials2-settle_replay.err` と `D/marker-before.err` は負荷上限による中断、合格には含めない。

## 記録回帰と代表再測定

`2e7f440` では `target/p19/replay-final/` の再合成・競合・W16混在は完走したが、`target/p19/replay-final-record/report.json` の継続記録p50比 **1.100998** は回帰だった。[再照合前の記録](p19-record-recheck.md)に基づき、`src/store.rs`・`src/record.rs`・`src/cert.rs` で物体ごとのSQL文取得と世代照会のSQL再準備を減らした。独立レビュー `c9a16aaf-e375-433` が求めた「1個目の挿入後、2個目が破損した重複物体だった場合」は `tests/record_fast.rs` の `corrupt_second_blob_rolls_back_first_insert_and_receipt` を追加し、先行挿入が残らず先端・操作結果も変わらないことを確認した。

新規測定 `M=target/p19/replay-sql-main`。各側の中央値と試行別比の中央値を区別した。比較の入力、判定・打切り条件は[P16](p16-plan.md)・[P17](p17-plan.md)・[P19](p19-plan.md)・[W16起動条件](p19-w16-launch.md)のまま。

| 判定 | 結果 |
|---|---|
| `M/retry/report.json` | 先端更新時の失効コミット＋索引7620→0 B、再合成3491.5→549 µs（比0.159、12/12短縮）。再合成VFS書込比0.099、再合成＋再検証＋採用比0.463。通常・同時・混在の独立p50/p95比は最大1.029。 |
| `M/latency/report.json` | 固定回答1回、照会開始→検証済み採用137.03→84.11 ms（比0.611、12/12短縮）。回答開始からの比0.517、確認込み0.677。共有先ローカルは22.44→23.13 ms、対比1.039。 |
| `M/mixed-summary.json` | W16全体p95は1369.00→985.40 ms（比0.719、7/7短縮）。締切1100 ms以内は毎回14→16件、計98→112件、最終は両側112/112、保留0。毎秒11.68→16.23件。独立p50/p95比0.995/0.995。14試行で16端末のCLI区間の重なりは最小34.637 ms。 |
| `target/p19/replay-sql-record/report.json` | 4万件中2変更、W16の新しい9対で初回p50/p95比1.168/1.055、継続1.047/1.005、処理量0.968。初回の悪化、継続の遅延と処理量低下は残るが、今回は回帰閾値内。変更単体の効果とは断定しない。 |

`97337203-cf59-473` は中間集計、`843fb95a-ff02-453` は最終両版の復旧試験と代表値をJSONから独立検算した。独立した測定再実行ではない。主担当も両版の集計・比較前後の記録9対・再合成と遠隔とローカル各12対・混在224元票を照合し、版・実行ファイルとレビューのハッシュ、再計算結果を `D/cross-check.json` に残した。

## 再現方法と限界

[ビルド手順](p19-resume.md)で別名保存した両CLIを指定する。実行中のDB・鍵は使わない。`p16_batch`、`p9_record` は同じ版のrelease、対照は `target/p19/base` と `target/p19/p17-initial/trials`。出力先名は新しいものを指定する。

```sh
OLD=target/p19/correction-proof/normal
python3 -B tools/p19_opaque_gap.py "$OLD" --before
python3 -B tools/p19_settle_replay.py "$OLD" --before
for b in "$R/normal" "$R/trials"; do
  python3 -B tools/p19_opaque_gap.py "$b"
  python3 -B tools/p19_settle_replay.py "$b"
  python3 -B tools/p19_local_marker.py "$OLD" "$b"
  python3 -B tools/p19_local_marker.py "$OLD" "$b" --managed check
  python3 -B tools/p19_local_marker.py "$OLD" "$b" --managed settle
  python3 -B tools/p19_correction_gap.py "$b"
done
python3 -B tools/p19_opaque_gap.py "$R/trials" --case check-race --case check-local
python3 -B tools/p19_opaque_gap.py "$R/trials" --same-attempt-races
python3 -B tools/p19_remeasure.py new-record "$R/normal" "$R/trials" --phase record
python3 -B tools/p19_remeasure.py new-main "$R/normal" "$R/trials" --phase retry --phase latency --phase mixed --isolated-submit
```

別実機・WAN・人の判断時間・電源断・ignoredの40万パス転送は未検証。今回の再測定は代表条件のみ。以前の[長期試験](p19-results.md)は448波、1801/1808採用で無回答7件、全体p95未確定、履歴増加時の候補準備遅延が残る。内部統合などの局所補完が必要な条件を遠隔だけで達成したとはみなさない。
