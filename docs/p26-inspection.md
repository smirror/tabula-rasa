# P26: ローカルの依存関係と保持理由を調べる

`retention` の次の 3 コマンドは読み取り専用です。参照を動かさず、不足分も自動取得しません。

- `retention inspect HEAD` はコミット ID を指定し、履歴をたどらずにスナップショット全体を調べます。`--file PATH` または `--directory PATH` で範囲を絞れます。
- `retention evidence` は DB に記録された保持理由を `roots`、`transfers`、`staged_edits` に分けて示します。**出力にないことは、削除してよい根拠にはなりません。**
- `retention workspace ROOT` は指定した 1 件の復旧情報（`workspace.base`、更新先 `pending`、再実行用の `receipts`）を読みます。作業ファイルを走査せず、全ワークスペースを探索することもありません。

## 不足分を補い、新規ディレクトリで利用する

`retention fetch SOURCE HEAD` は指定したローカル DB から不足分だけを通常の保存領域に取り込みます。`retention restore HEAD DEST` はローカルのデータだけを使い、新規ディレクトリに元の相対パスを保って展開します。どちらも `--file PATH` または `--directory PATH` で範囲を絞れます。前者は DB へ書き込み、後者は既存の展開先を上書きしません。いずれも固定解除や回収を許可する操作ではありません。

取り込みは追加分の本文・索引等の合計が 256 MiB まで、展開は 10 万ファイル・展開後の本文合計 2 GiB までです。範囲が大きい場合はファイルやサブディレクトリに分け、展開先は分けてください。

## 部分取得した DB で試す

新しく用意した空の作業ディレクトリで、`TABULA` にローカルの `tabula-rasa` 実行ファイルの絶対パスを設定し、Bash と `jq` で実行します。テスト用の DB を 2 つ作り、`fetch-paths` でローカル間のみ転送します。ネットワークは使いません。

```bash
set -euo pipefail
hub() { "$TABULA" --db hub.rocks "$@"; }
dev() { "$TABULA" --db dev.rocks "$@"; }
hub init
mkdir -p source/d/sub source/d-alt
echo first > source/d/a
echo second > source/d/sub/x
chmod +x source/d/sub/x
echo outside > source/d-alt/x
base=$(hub tip work)
hub record-fast work "$(jq -r .head <<<"$base")" "$(jq .generation <<<"$base")" source seed seed d/a d/sub/x d-alt/x
seed=$(hub tip work)
head=$(jq -r .head <<<"$seed")
dev init --terminal
dev fetch-paths hub.rocks "$head" d/a
dev branch revise "$head"
before=$(dev tip revise)
dev workspace create ws revise "$head" "$(jq .generation <<<"$before")" d/a

inspect() { dev retention inspect "$head" "$@"; }
inspect --file d/sub/x | jq '{ready, missing}'  # false: d/s のノードが未取得
if inspect --file d/b; then exit 1; fi         # 存在しないと確定済み。エラーが正常
dev retention fetch hub.rocks "$head" --directory d | jq -e '.ready'
inspect --directory d | jq '{ready, executable: .files["d/sub/x"].executable}'  # 両方 true
dev retention restore "$head" offline --directory d | jq -e '.ready'
test -x offline/d/sub/x && test ! -e offline/d-alt
inspect | jq .ready                            # false: d-alt は範囲外だった
dev fetch-paths hub.rocks "$head" d-alt/x
inspect | jq .ready                            # true
dev retention evidence
dev retention workspace ws
[[ $(dev tip revise) == "$before" && $(hub tip work) == "$seed" ]]
```

`ready: false` は検査自体には成功し、指定範囲に未取得の依存先があるという意味です。`missing` には探索が止まった位置が入ります。対して、指定パスが存在しないと手元の情報で確定できる場合は、JSON を出さずに非ゼロで終了します。
