# P26: オフラインでファイルと DB を復旧する

**ファイルを取り出すには固定（pin）、端末の DB 自体を失った場合に備えるには独立したバックアップ**を使います。固定は端末の DB 内にあるため、その DB を失うと固定も失います。

## 新しい端末に必要な範囲を固定する

`init --terminal --offline` を明示して、まだ存在しないパスに専用の端末 DB を作ります。通常の `init` や `init --terminal` では有効になりません。互換性のない別形式で、既存 DB の移行や自動有効化はありません。この端末はハブにも取得元にもなれません。

- `retention pin SOURCE NAME HEAD` は別の actor を持つローカルの通常 DB を取得元に、コミット ID `HEAD` のスナップショットを名前付きで固定します。履歴はたどりません。`--file PATH` または `--directory PATH` で範囲を絞れます。依存先が足りなければ、不完全な固定は残しません。
- 固定用の領域は通常の保存領域とは別です。固定しても参照は動かず、[通常領域の検査・展開](p26-inspection.md)から固定用のコピーは見えません。`retention restore-pin NAME DEST` は取得元に接続せず、固定した範囲を元の相対パスで新規ディレクトリに展開します。
- 1 回の固定で新たに格納できる量は、各オブジェクトのデータ長に 128 バイトずつ加えて合計 64 MiB まで、固定台帳は 16 MiB までです。展開は 10 万ファイル、本文合計 2 GiB までです。同じ本文を複数のパスで使う場合も展開後の総量を固定確定前に検査します。上限を超えた場合は対象を分けて別の名前で固定してください。

`retention holdings` の `pins` は解除済みも含む名前別の記録、`deadlines` は現存する固定用オブジェクトごとの保護最終秒（Unix 秒、その秒を含む）です。`null` は無期限です。複数の固定が共有する場合は最も長い保護が優先され、通常領域とも重なる `ordinary_overlap` の ID は無期限に保護されます。

**`retention release NAME` は既定で解除後も無期限に保持します。** 解除は削除ではありません。有限にするには解除時に `--keep-seconds N`（正の秒数）を指定します。解除条件は後から変更できず、解除した名前も再利用できません。解除前なら `retention lease NAME LEASE UNTIL` で将来の Unix 秒まで保護を追加・延長できます。有限の場合も解除時刻からの保持期限と各リース期限のうち最も遅い秒まで保護されます。期限経過だけでは削除の許可になりません。

## バックアップから別の DB を復元する

1. 書き込みを止め、ローカル DB に対して `retention backup ARCHIVE` を実行します。新規ファイルに論理レコードとオブジェクトを保存します。オフライン端末なら固定台帳と固定用データも含みます。未取得の履歴や範囲外のデータを取得元から補うことはありません。
2. 成功時の JSON の `digest` を期待値 `EXPECTED` として、対象 DB・世代と対応付けて記録します。これは専用の接頭辞を含めて計算した SHA-256（小文字の十六進数 64 桁）で、ファイル単体の SHA-256 ではありません。アーカイブ内に期待値はありません。
3. `--db NEW_DB restore-backup ARCHIVE EXPECTED` を明示的に実行します。`restore-backup` は `retention` の下ではなく、トップレベルのコマンドです。復元先は事前に初期化しません。形式とダイジェストを検査し、派生索引を再構築して DB を開き直し、照合後に新規パスへ配置します。既存 DB の上書き、稼働先の自動切り替え、サービスの自動起動はありません。
4. `--db NEW_DB retention verify-backup ARCHIVE EXPECTED` でアーカイブと復元 DB の両方を期待値と照合し、必要なファイルも実際に展開して確認します。元 DB でも照合できますが、保存後に内容が変われば一致しません。照合だけでは復元試験の代わりになりません。

形式上の上限は全体 256 MiB、100 万行、キー 64 KiB、値 64 MiB です。RocksDB ディレクトリの複製ではなく、ロック、TLS の認証情報、ワークスペースの実ファイルは含みません。必要なものは別途保全してください。

運用では、管理者だけが書き込める親ディレクトリと信頼できる時計を使います。時計が台帳の `watermark` より前に戻ると検査に失敗します。アーカイブは機密データとして元 DB と障害を共有しない媒体で保護し、期待値はさらに別の改ざんされにくい記録に保管してください。両方を差し替えられると照合では検知できません。復元 DB は元と同じ `actor` を持つため、隔離して検証し、旧 DB と同時に稼働させないでください。

## 空のディレクトリで復旧を試す

空のカレントディレクトリで、`TABULA` にローカルの `tabula-rasa` 実行ファイルの絶対パスを設定し、Bash と `jq` で実行します。この例は新しく作る架空のデータだけを使い、実データを変更せず、通信も削除もしません。取得元と端末を順に改名して元のパスを使えなくします。演習に限り、期待値はシェル変数に保持し、バックアップも同じ作業ディレクトリに置きます。

```bash
set -euo pipefail
umask 077
[[ ${TABULA:?} = /* && -x $TABULA ]]
src() { "$TABULA" --db source.rocks "$@"; }
term() { "$TABULA" --db terminal.rocks "$@"; }
copydb() { "$TABULA" --db recovered.rocks "$@"; }

base=$(src init)
mkdir -p fixture/notes
printf 'sample\n' > fixture/notes/a
printf 'outside\n' > fixture/b
src record-fast work "$(jq -er .head <<<"$base")" "$(jq -er .generation <<<"$base")" fixture seed seed notes/a b
head=$(src tip work | jq -er .head)
term init --terminal --offline
term retention pin source.rocks sample "$head" --file notes/a | jq -e '.ready'
term retention holdings | jq -e --arg h "$head" '.pins.sample.head == $h and .pins.sample.release == null'

mv source.rocks source.away
mv fixture fixture.away
term retention restore-pin sample first | jq -e '.ready'
cmp fixture.away/notes/a first/notes/a
[[ ! -e first/b ]]
if term retention restore-pin sample first; then exit 1; fi
term retention release sample | jq -e '.pins.sample.release.at != null and .pins.sample.release.keep_seconds == null'
term retention holdings | jq -e '(.deadlines | length > 0) and all(.deadlines[]; . == null)'

report=$(term retention backup terminal.dump)
expected=$(jq -er '.digest | select(test("^[0-9a-f]{64}$"))' <<<"$report")
term retention verify-backup terminal.dump "$expected" | jq -e --argjson r "$report" '. == $r and .offline'
if term retention backup terminal.dump; then exit 1; fi
mv terminal.rocks terminal.away
copydb restore-backup terminal.dump "$expected" | jq -e --argjson r "$report" '. == $r'
if copydb restore-backup terminal.dump "$expected"; then exit 1; fi
copydb retention verify-backup terminal.dump "$expected" | jq -e --argjson r "$report" 'select(. == $r)'
copydb retention holdings | jq -e '.pins.sample.release.at != null and all(.deadlines[]; . == null)'
copydb retention restore-pin sample second | jq -e '.ready'
cmp fixture.away/notes/a second/notes/a
[[ ! -e second/b ]]
```

`if` 内の 3 回は既存の展開先、アーカイブ、復元先 DB への上書きが拒否され、非ゼロで終了するのが正常です。最後の照合では、実際の `digest`、`actor`、`rows`、`objects` などを含む JSON を出力します。
