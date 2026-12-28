# P17 部分レプリカからの競合解消

初期遠隔 `796a3ca`、[事前判定](p17-plan.md) `7b655e6`、運用者の往復削減 `75bb715`。固定回答で**競合照会開始から検証済み採用応答まで140.82→86.12 ms**。12対すべてで短縮し、各対の比の中央値で38.4%減った。旧P15が対応しない操作のため、遠隔の対照はこの初期実装。人の判断を38.4%短縮したという意味ではない。

## 操作

`--db LOCAL` を付けて `connect origin --addr HOST:PORT --name localhost --ca CA --cert CLIENT --key KEY --peer SERVER`。接続を認証後に登録する。設定は秘密鍵を複製せず参照先とサーバーの固定leafを保持する。アドレス変更は同じleafでの `--update`。`via origin ...` は従来の `remote` の鍵と接続先指定を省略する。

1. `pin origin edit index.md guide.md plot.png check` はmainの版IDと世代を一緒に読み、指定した版から選択した経路と本文だけを取得。ローカル作業名と固定票を同時に新規作成する。既存作業名への上書きは拒否。`pinned origin edit` は後からオフラインでも当時の組を返す。作業ファイルは展開しない。
2. 通常の `record-fast` 等で複数版をオフライン作成してから `via origin push BASE HEAD TRANSFER`。続いて `via origin hub submit HEAD job [--after hub/b/first]`。元票は `via origin hub status job`。移動履歴や基点が足りない場合は送信を完了扱いにしない。
3. `via origin hub inspect job` は本人の元票について、採用済み、依存待ち、準備可、競合、検査失敗を区別する。比較が必要なときだけ対象名と状態・基点・左右の案、属性、ファイルID、関係する移動、判断キーと回答済みかを提示する。運用者の `prepare` は無関係な両案の本文を返さない。
4. `via origin hub answer job TICKET '{"x":{"data":[65],"executable":false}}'` は合成データ `A` を選ぶ例。値 `null` は明示削除。未取得は削除でない。単独パスは別々に回答でき、つながった移動・名前空間は一組で回答する。先端の変化時には再照会する。不変の内容・属性・ID・前提・設定・移動・依存だけから一致する判断を再利用し、異なる判断は旧票を破壊せず新たに求める。回答だけでは先端は進まない。
5. 運用者が `via origin hub select hub/a/job`、`hub check CANDIDATE`、`hub publish PROOF REQUEST`。両方の権限を持つ運用者なら `via origin hub settle hub/a/job REQUEST` の1要求で同じ3段階を呼べる。検証内容、試行の失効、権限の再照合、原子的な確定は省かない。失敗時は `inspect` で本人の入力に帰属する修正可能範囲を確認し、`hub correct job CANDIDATE JSON` で修正版を作る。運用者がその新候補を再検証してから採用する。他者の入力を直す権限ではない。最後は元の `status` で採用先を確認する。

## 実作業と反例

通常releaseでAが文書2・画像・設定だけを固定し、共有先を停止中に2回記録。B先行後にAの1件に回答、Cの独立採用後もその判断を再利用してAを採用。作業ファイルと元の固定票の不変を検査し、別名で最新の文書1件だけを取得して次の版を提出・採用した。A/B/CのDB内本文量は最後でも117/42/14 B、無関係な1 MiBは未取得。初期測定のAの最初の固定はTLS送4350/受9364 B、次の固定4323/6108 B。別の監査端末の明示的な全転送と分けた。`target/p19/p17-{abc,correct,cases2}.json`、初期の段階別記録は `target/p19/p17-initial/abc.json`。

| 場合 | 確認結果 |
|---|---|
| 別行 | 自動統合、判断0、4版復元 |
| 移動と削除 | 2パスを不可分の1組で判断、4版復元 |
| 並行amend | 1件判断、両下書きと書換え・後継を含む7版復元 |
| 同名再作成 | 本文が同一でも別IDは以前の判断を使わず1件再回答、6版復元 |
| 複数競合 | x/y両方に回答。無関係なzの更新で両方再利用。x側の変更時はxだけ再提示、yの再回答なし。6版復元 |
| 組合せ失敗 | 個別検査2件は成功、同時に有効なら失敗。AによるBの修正は拒否。Aの修正1件を再検証し両元票が同じ版で採用 |

## 性能と判断待ち

単位ms、各12試行の中央値。同一Mac上の異なるDBと実際のTLS。遠隔は固定回答を返す同じ提出者、同じ運用者、同一の閉じた規則。ステップを端末から共有先にまとめた分も実時間に含む。`target/p19/answer-main/{version.json,report.json,*.jsonl}`。採用12/12、未決0、全条件で照合成功。

経路 | 照会→採用 | 回答開始→採用 | 照会→結果照会完了 | TLS送/受 B
---|---:|---:|---:|---:
初期遠隔 |140.82|112.64|168.17|13160/13121.5
運用3操作を1要求 |86.12|57.64|115.31|8732.5/9172
P15 共有先ローカル |22.99|17.48|27.41|なし
変更後ローカル |23.11|17.59|27.63|なし

回答開始→採用の対比は0.516、結果確認込み0.684。ローカルは主指標比1.017で許容内。局所の外部コマンド検証を遠隔より遅い/速いと一般化しない。別試験 `target/p19/live-decision.json` は独立エージェントが実際の両案を読み、混ぜる文章をその場で決めた。提示27.22 ms、判断と受渡し待ち2736.46 ms、回答後採用まで57.16 ms、元票確認26.79 ms、計2847.63 ms。採用版を再読。1例だけで、人間の回答時間は未測定。

```sh
# 各版で cargo build --release --offline --locked --bin tabula-rasa
# 遠隔計測用はさらに --features hub-trials。上記の版別に別名で保全。
python3 -B tools/p17_flow.py target/p19/p17-final/normal
python3 -B tools/p17_cases.py target/p19/p17-final/normal
PYTHONPATH=tools python3 -B -c 'from p17_flow import failed_pair,run; run(failed_pair)' target/p19/p17-final/normal
TABULA_TRIAL_STATS=1 python3 -B tools/p17_latency.py target/p19/answer-main 12 initial=target/p19/p17-initial/trials fast=target/p19/p17-final/trials p15=target/p19/base/tabula-rasa local=target/p19/p17-final/normal
```

`tools/p17_judgment.py` の冒頭に独立判断試験の操作を記載。実験用の閉じた一時環境だけを使い、発行した証明書・資格情報・ストア・常駐プロセスを終了後に残さない。
