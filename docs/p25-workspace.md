# workspace: 選択ファイルの展開・更新・復旧

workspace は、ディレクトリと作業名、選択パス、最後に展開した版 (`base`) の対応を保存します。操作はすべてローカルで完結し、DB の内容と参照は変更しません。

## コマンド

いずれも `tabula-rasa --db DB workspace ...` の形で実行します。

| コマンド | 内容 |
|---|---|
| `create ROOT TASK HEAD GENERATION PATH...` | 新しいディレクトリに展開します。 |
| `attach ROOT TASK HEAD GENERATION PATH...` | 既存ディレクトリを結び付けます。選択パスは指定版と完全に一致している必要があります。未追跡ファイルは残せます。 |
| `status ROOT` | `base` と実ファイルを比較します。 |
| `plan ROOT HEAD GENERATION` | 更新内容を JSON で出力します。作業ファイルは変更しません。 |
| `apply ROOT PLAN_JSON_FILE REQUEST` | 保存した計画を適用します。 |
| `recover ROOT REQUEST` | 中断した更新を完了します。 |

Rust では `Repo::workspace_create` などの同名メソッドと `tabula_rasa::workspace` の型を使います。

`HEAD` と `GENERATION` は、同じ `tip TASK` の結果を指定します。`plan` と更新開始の時点で、作業の現在の先端と一致しなければ失敗します。任意の版を使う場合は、先にその版から `branch` で作業を作り、その作業に結び付けます。

## 実行例

`TABULA` にバイナリの絶対パスを指定し、`jq` を用意して、新しい一時ディレクトリで実行します。何も削除しません。

```bash
set -euo pipefail
: "${TABULA:?set TABULA to the absolute path of the binary}"
t() { "$TABULA" --db db.rocks "$@"; }

t init > init.json
t tip work > t0.json

# 別の作業元 source から初版を記録する
mkdir source
printf 'a1\n' > source/a.txt
printf 'b1\n' > source/b.txt
printf 'd1\n' > source/d.txt
t record-fast work "$(jq -er .head t0.json)" "$(jq -er .generation t0.json)" \
  source seed-1 'seed' a.txt b.txt d.txt > seed.json
t tip work > t1.json

# A と B だけを展開する。D は展開しない
t workspace create ws work "$(jq -er .head t1.json)" "$(jq -er .generation t1.json)" \
  a.txt b.txt > created.json
test ! -e ws/d.txt

# 手元で A を編集し、未追跡の C を置く
printf 'local a\n' > ws/a.txt
printf 'untracked c\n' > ws/c.txt

# 作業元で B を更新する
printf 'b2\n' > source/b.txt
t record-fast work "$(jq -er .head t1.json)" "$(jq -er .generation t1.json)" \
  source remote-1 'update b' b.txt > remote.json
t tip work > t2.json

# 計画は workspace の外に保存する
t workspace plan ws "$(jq -er .head t2.json)" "$(jq -er .generation t2.json)" > plan.json
jq -e '(.changes | keys) == ["b.txt"]' plan.json > /dev/null
t workspace apply ws plan.json update-1 > applied.json

test "$(cat ws/a.txt)" = 'local a'
test "$(cat ws/b.txt)" = 'b2'
test "$(cat ws/c.txt)" = 'untracked c'
test ! -e ws/d.txt

t workspace status ws > status.json
jq -e '.pending == null
  and .files["a.txt"] == "modified"
  and .files["b.txt"] == "unchanged"
  and .files["c.txt"] == "untracked"
  and (.files | has("d.txt") | not)' status.json > /dev/null

# 同じ要求の再送は、保存済みの結果を返す
t workspace apply ws plan.json update-1 > replay.json
cmp applied.json replay.json
t workspace recover ws update-1 > recovered.json
cmp applied.json recovered.json
```

## 選択範囲

- 展開と更新の対象は選択パスだけです。指定版に存在しないパスも、任意のファイルとして選択できます。後の版で追加されれば、更新で展開されます。
- `status` はディレクトリ内の実ファイルと選択パスを調べます。選択していないリポジトリ全体は走査しないため、展開していない対象外ファイルは一覧に出ません。
- 選択範囲は固定です。名前変更は旧パスの削除と新パスの追加として扱います。追従するには、作成時に両方のパスを選択してください。旧パスだけなら新パスは展開されず、新パスだけなら旧パスは管理されません。
- Rust API に渡すパスは、昇順かつ重複なしにします。`a` と `a/b` のように一方が他方の親になる組は指定できません。

## 状態

`status` の `pending` は中断中の要求名で、なければ `null` です。`files` の値は次のとおりです。

| 状態 | 意味 |
|---|---|
| `unchanged` | 選択パスが `base` と一致します。両方に存在しない場合も含みます。 |
| `modified` | 選択パスが `base` と異なります。 |
| `deleted` | 選択パスが `base` にあり、手元にありません。 |
| `added` | 選択パスが `base` になく、手元にあります。 |
| `untracked` | 選択外で、`base` のファイルではありません。 |
| `outside_scope` | 選択外ですが、`base` にあるファイルです。 |
| `unavailable` | 必要なデータや索引が手元に欠けていて、判定できません。 |
| `unsupported` | シンボリックリンク、ファイルとディレクトリの衝突、扱えないパスなどです。 |

`base` にない手元のファイルは、選択パスであれば追加 (`added`)、選択外であれば未追跡 (`untracked`) として区別します。

`unavailable` は、削除、未追跡、変更なしのいずれも意味しません。不足の原因は、この表示だけでは特定できません。

手元に UTF-8 でない名前があると、未追跡であっても `status` は `unsupported` を表示せずに失敗し、`pending` を含む JSON を出力しません。中断中の要求がないとは判断しないでください。名前と内容は変えずに保全します。要求名が分かっていれば、その名前で `recover` を実行します (照合条件は通常の復旧と同じです)。分からなければ、そこで止めてください。

workspace の `status` は `base` と実ファイルの比較であり、作業 (task) の状態とは別です。作業の先端が進んだかは `tip TASK` で確認してください。閲覧用のコマンドや作業の状態を確認するコマンドは workspace の `status` とは別のもので、実行しても `base` は自動では更新されません。

## 中断と復旧

更新は複数ファイルをまとめて不可分には行いません。中断すると、更新前後のファイルが混在することがあります。

1. `status ROOT` の `pending` を確認します。
2. 要求名があれば `recover ROOT REQUEST` を実行します。同じ計画と同じ要求名で `apply` を再実行しても再開できます。開始済みの更新は、作業の先端がその後進んでも、保存した計画の版まで完了します。
3. `pending` が `null` で、その要求が完了済みなら、`recover` や同じ `apply` は保存済みの結果を返します。
4. 中断が更新意図の保存前なら、記録はなく、`recover` は NotFound になります。同じ計画と要求名で `apply` を再実行してください。先端が進んでいた場合は、計画を作り直します。

## 競合と手動復旧

競合が出たら、ファイルを上書きしたり削除したりする前に、手元の編集を workspace の外へコピーしてください。

- 更新開始前 (`pending` が `null`): 対象ファイルを `base` の内容と実行権限に戻し、計画を作り直して、新しい要求名で適用します。その後、退避した編集を手作業で反映します。
- 中断中 (`pending` あり): 復旧は中断後の編集を上書きしません。まず編集を別の場所に退避します。照合条件は進み具合で異なり、完了済みのファイルは更新後、未到達のファイルは更新前と一致する必要があります。更新前後のどちらでもよいのは、処理中の 1 ステップだけです。一致の判定には、ファイルの有無と実行権限も含みます。`status` で分かるのは要求名だけで、どのステップかは分かりません。保存した計画とエラーの診断を基に対象を戻し、同じ要求名で `recover` を再実行します。判断できなければそこで止め、workspace 全体をそのまま保全してください。ステップを推測したり、メタデータを編集したりしないでください。
- 正しい状態が分からない場合や、メタデータが壊れた場合は、元のディレクトリを残し、別の場所に新しい workspace を作って必要な編集を手作業で移します。過去の版が必要なら、先にその版から `branch` で作業を作ります。

`.tabula` は予約されたメタデータディレクトリです。編集や削除はしないでください。削除して作り直すのではなく、新しい workspace を作ります。

## 運用上の制限

- 書き込む主体は、協調する 1 者だけにします。ロックはエディタなどの外部の書き込みを止めません。`apply` と `recover` の実行中は編集しないでください。
- `record-fast` などの従来の記録操作を実行しても、workspace の `base` やファイルは自動では更新されません。更新には `plan` と `apply` を使います。
- メタデータとローカルの inode による識別で、workspace のコピーや置き換えを防ぎます。同じファイルシステム内の名前変更では識別情報が保たれる場合があるため、移動が常に拒否されるわけではありません。ただし、workspace は移動しないことを推奨します。
- workspace はデータベースディレクトリの中には置けません。
- workspace 全体は単一のローカルファイルシステムに置き、内部にマウントポイントを作らないでください。メタデータディレクトリや、確認する選択パス (途中のディレクトリを含む) がルートと異なるデバイスにある場合は拒否します。`attach` は内部のディレクトリのマウントも拒否します。判定にはデバイス番号を使うため、同じファイルシステムの bind mount は識別できません。これもサポート対象外です。
- この検査は、更新をアトミックにするものではありません。検査後にマウントを追加すると、更新が途中で止まることがあります。その場合は、マウントを外してから `recover` を試してください。
- ローカルのリポジトリハンドルが必要です。
- 自動マージと GC (不要データの自動回収) はありません。

## CI

担当はリポジトリの保守者です。プルリクエストと `main` への push で実行します。定義は `.github/workflows/rust.yml` の `build` ジョブ、ステップ `Verify workspace updates and recovery in both test runs` です。既定機能と全機能の両方のテストで、指定した workspace テストの成功を確認します。

`Missing successful P25 test: SUITE / CASE` で失敗したら、該当するテストログで、失敗、無視、名前変更、未実行のどれかを確認して直します。意図した名前変更なら CI の一覧も更新します。検査を通すためだけに項目を削除しないでください。
