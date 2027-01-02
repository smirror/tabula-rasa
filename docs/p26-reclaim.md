# P26: 復元を確かめてから端末の固定用データを回収する

**回収できるのは、`init --terminal --offline` で新設した端末 DB の固定専用領域にだけ存在し、すべての保護期限を過ぎたオブジェクトです。** 既存の `gc` はキャッシュの保守用で、この回収とは別です。期限が来ても自動では何も消えません。バックアップ、復元、計画、適用はそれぞれ管理者が明示的に行います。

## 誰が何を保護するか

- 作業者は切断前に必要な範囲を `retention pin` で固定し、利用中は解除しません。解除前なら `retention lease NAME LEASE UNTIL` で将来の Unix 秒まで保護を追加・延長できます。各 DB とワークスペースの管理者は、切断中の作業、未送信の変更、別端末での利用を個別に確認してください。端末の台帳からリモートの保持状況や利用終了は推定できません。確認できなければ無期限のままにします。
- `retention release NAME` は**既定で解除後も無期限**です。有限にするには解除時に `--keep-seconds N`（正の整数）を指定します。後から条件を変更したり、解除した名前を再利用したりはできません。解除時刻に N 秒を加えた値と全リース期限の最大値が保護最終秒です。共有する固定のうち最長の保護が優先され、`now > protected_through` で初めて候補になります。等しい秒はまだ保護中です。
- 端末管理者は `retention holdings` の `pins`、`deadlines`、`ordinary_overlap` を確認します。`deadlines` の `null` は無期限です。通常領域にもある ID はローカル参照がなくても無期限に保護されます。通常のオブジェクト、操作記録、証明書は回収しません。固定台帳には回収済み ID と適用結果が残ります。これらの一次データと、復元時に再構築できる派生索引を区別してください。

[保持理由と作業状態の検査](p26-inspection.md)は削除許可の一覧ではありません。未解決の転送やステージ中の編集があれば先に解決します。別 DB の作業ファイルや未取得データは端末のバックアップでは復旧できません。

## 適用前の確認

信頼できる時計と Unix のローカルファイルシステムを前提にします。Windows など非 Unix 環境は対象外です。管理者が専有する非公開の親ディレクトリで、全利用者がロックに従い、他の書き込みやパスの差し替えを止めてください。協調的なロックは悪意ある変更を防ぎません。

1. [バックアップと復元](p26-recovery.md)に従い、対象端末の `retention backup ARCHIVE` が返す `digest` を、アーカイブとは別の信頼できる記録に保管します。アーカイブは両 DB の外にある所有者だけが読める読み取り専用の通常ファイル（`0400`、リンク数 1）とし、実運用では端末と障害を共有しない媒体に保全します。
2. `--db PROOF restore-backup ARCHIVE EXPECTED` で対象と入れ子にならない独立の新規 DB に復元します。復元先は同じ actor を持つため隔離し、書き換えず、稼働させません。`verify-backup` の照合だけでは復元の証拠になりません。
3. 対象端末で `retention plan ARCHIVE EXPECTED PROOF` を実行し、`actor`、`generation`、`backup`、`checked_at`、`reason` と候補ごとの ID・種類・サイズ・保護最終秒を確認します。空なら適用しません。候補が 4,096 件を超える場合は一部だけを選ばず計画を拒否します。
4. 承認した計画の `token` をそのまま `retention apply ARCHIVE EXPECTED PROOF TOKEN` に渡します。初回は計画時点の候補と証拠を再検査し、回収と台帳更新を一括で確定します。`removed` は計画の `candidates` に対応します。`objects_before/after` と `bytes_before/after` は固定領域の件数と本文長の合計、`bytes` は回収した論理バイト数です。DB の管理情報や WAL、媒体上の割り当てを含まず、空き容量の増加も物理的な消去も保証しません。

## 合成データだけで適用と復旧を試す

**以下は実際に削除を伴います。新しい空の専用ディレクトリでのみ実行してください。** Bash、`jq`、`TABULA` に設定したローカル実行ファイルの絶対パスを使います。通信は行いません。演習に限り期待値を変数に保持し、同じ親の下に全 DB とアーカイブを置きます。`a` の本文と専用の木ノードを回収し、`b` は別の固定、`c` は通常領域への取得で保護します。

```bash
set -euo pipefail
umask 077
[[ ${TABULA:?} = /* && -x $TABULA ]]
src() { "$TABULA" --db source "$@"; }
term() { "$TABULA" --db term "$@"; }
r() { term retention "$@"; }
src init
term init --terminal --offline
mkdir input
printf 'expired\n' > input/a
printf 'active\n' > input/b
printf 'ordinary\n' > input/c
base=$(src tip work)
src record-fast work "$(jq -er .head <<<"$base")" "$(jq -er .generation <<<"$base")" input seed seed a b c
head=$(src tip work | jq -er .head)
full=$(r pin source old "$head")
a=$(jq -er '.files.a.data' <<<"$full")
b=$(jq -er '.files.b.data' <<<"$full")
c=$(jq -er '.files.c.data' <<<"$full")
r pin source keep "$head" --file b | jq -e '.ready'
r fetch source "$head" --file c | jq -e '.ready'
mv source disconnected
r release old --keep-seconds 1 | jq -e --arg a "$a" --arg b "$b" --arg c "$c" '
  .deadlines[$a] == (.pins.old.release.at + 1) and
  .deadlines[$b] == null and (.ordinary_overlap | index($c) != null)'
sleep 3
expected=$(r backup term.arc | jq -er .digest)
"$TABULA" --db proof restore-backup term.arc "$expected"
"$TABULA" --db proof retention verify-backup term.arc "$expected"
plan=$(r plan term.arc "$expected" proof)
jq -e --arg a "$a" --arg b "$b" --arg c "$c" 'select(
  ([.candidates[] | select(.kind == "blob") | .id] == [$a]) and
  (.checked_at as $now | all(.candidates[]; .id != $b and .id != $c and .protected_through < $now)))' <<<"$plan"
token=$(jq -er .token <<<"$plan")
apply_plan() { r apply term.arc "$expected" proof "$token"; }
receipt=$(apply_plan)
jq -e --argjson p "$plan" 'select(.replay == false and .token == $p.token and
  .removed == $p.candidates and .bytes_after == (.bytes_before - $p.bytes))' <<<"$receipt"
after=$(r holdings)
apply_plan | jq -e --argjson first "$receipt" 'select(. == ($first + {replay:true}))'
[[ $(r holdings) == "$after" ]]
r restore-pin keep kept | jq -e '.ready'
r restore "$head" normal --file c | jq -e '.ready'
cmp input/b kept/b
cmp input/c normal/c
"$TABULA" --db fresh restore-backup term.arc "$expected"
"$TABULA" --db fresh retention verify-backup term.arc "$expected"
"$TABULA" --db fresh retention restore-pin old recovered | jq -e '.ready'
for f in a b c; do cmp "input/$f" "recovered/$f"; done
```

初回は `replay: false`、同じトークンと期待値での再実行は `replay: true` です。後者は保存済みの受領記録を返すだけで、再削除もアーカイブの再検証もしません。回収後の `term` では `old` 全体を展開できません。最後の `cmp` は、回収前のアーカイブから新たに復元した `fresh` で全ファイルが元の内容に戻ったことを確認します。

## 証拠が古い・壊れている、結果が不明な場合

拒否されたら適用を止め、時計、台帳、転送、期待値と復元先を確認します。健全な端末が更新された場合は新規バックアップから、復元先だけが変わった場合は信頼できるアーカイブから別の新規 DB に復元し直し、再計画・再確認します。壊れた証拠から期待値を作り直したり、台帳を手で直したりしないでください。端末自体が疑わしければ原本を保全し、既知の正常なバックアップを隔離復元して内容を比較します。

応答を失った場合は、媒体と DB が健全であることを確認してから同じ引数で再実行します。未確定なら初回適用になり得るため、照会だけの目的では実行しません。電源断や機器障害後の永続性はハードウェアにも依存します。状態を確定できなければ回収を続けず、独立した復元先で検証してください。
