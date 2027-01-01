# Tabula Rasa の使い方

3 ファイルを記録し、別の端末でそのうち 2 ファイルだけを編集します。変更を元の DB に戻し、内容を確認して `main` に採用した後、別の場所に復元します。**記録・同期・採用のいずれも、編集中のファイルを書き換えません。**

旧版で作ったDBの扱いと、`--json-errors` で返るエラーの読み方は[互換性とエラー分類](p22-compatibility.md)にまとめています。

## ビルドと準備

macOS / Linux で Rust stable、Cargo、C/C++ コンパイラ、libclang、AWS-LC のビルド環境を用意します。libclang が自動検出されない場合は `LIBCLANG_PATH` にそのディレクトリを指定します。インストールする場合はソースのルートで `cargo install --locked --path .` を実行し、Cargo の `bin` ディレクトリを `PATH` に加えます。

`--db` には単一ファイルではなく、ローカルの RocksDB ディレクトリを指定します。`init` は既存の親ディレクトリの下に未使用の名前で [v3（`sync-wal`）](rocksdb-format.md) の DB を作ります。SQLite ファイルはそのまま開けません。[SQLite v2 からの移行手順](migrate-v2.md)を参照してください。

以下はインストールせずに試す手順です。JSON の読み取りに `jq` を使います。ソースのルートから同じ Bash セッションで順に実行し、エラーが出たらその段階で止めてください。実験用のデータだけを使います。

```bash
cargo build --locked --release --bin tabula-rasa
trasa="$PWD/target/release/tabula-rasa"
demo=$(mktemp -d) && cd "$demo"
pwd
hub() { "$trasa" --db hub.rocks "$@"; }
dev() { "$trasa" --db dev.rocks "$@"; }
hub init
dev init --terminal
```

`hub` は完全な履歴を保管する側、`dev` は作業端末です。`--terminal` で作った DB は後から管理共有先にはできません。DB と確認票は作業ディレクトリの外に置きます。

## ファイルを確認して記録する

作業先端 `work` に記録します。パスは作業ルート `start` からの相対パスです。`check` は指定したファイルだけを確認し、`record` はその確認票を使って版を作ります。

```bash
mkdir -p start/docs
printf 'Hello\n' > start/docs/guide.md
printf 'Draft\n' > start/docs/news.md
printf 'Keep this file\n' > start/notes.txt
hub check work start docs/guide.md docs/news.md notes.txt > seed.json
base=$(hub record seed.json start seed-1 '初稿' | jq -er .head)
hub tip work
hub show "$base"
```

`head` は版 ID、`generation` はその作業先端の世代です。上の例では確認した変更をすべて記録しました。一部だけなら `record` のメッセージの後に対象パスを並べます。残した変更は次回改めて `check` します。確認票は作成した DB 専用です。

## 必要な範囲だけ取得し、オフラインで編集する

`fetch-paths` は指定した版の対象パスに必要な索引と本文だけを取得します。`branch` でその版から作業を始め、`view` でまだ存在しないディレクトリに展開します。

```bash
dev fetch-paths hub.rocks "$base" docs/guide.md docs/news.md
dev branch revise "$base"
dev view revise edit docs/guide.md docs/news.md > view.json
gen=$(jq -er .pinned.generation view.json)
test ! -e edit/notes.txt

# ここから記録と差分確認までは hub.rocks が不要
printf 'Hello, world!\n' > edit/docs/guide.md
printf 'Ready\n' > edit/docs/news.md
dev work-status "$base" edit docs/guide.md docs/news.md --text
dev check revise edit --at "$gen" docs/guide.md docs/news.md > edit.json
rev=$(dev record edit.json edit edit-1 '挨拶とお知らせを更新' | jq -er .head)
dev diff "$base" "$rev" docs/guide.md docs/news.md --text
```

`--at` は展開時の世代から先端が進んでいたら確認を拒否します。世代だけを最新値に差し替えず、新しい `view` と手元の変更を比較してください。`view` で展開した場所は、作業名との対応を自分で管理します。対応を保存して選択ファイルを更新するには [workspace](p25-workspace.md) を使います。どちらも同じ場所を複数人で更新しません。

`diff` に指定できるのはファイルです。ディレクトリ指定は拒否します。全体のメタデータを比較するならパスと `--text` を省略します。両版で存在しないパスは入力エラー、片方だけなら追加または削除、同一内容・属性ならそのファイルの差分はありません。索引が未取得の場合は `need index` が示す版とパスを追加取得してください。`store busy` はストアの待ち時間超過で、`unknown ref`（該当する先端なし）とは異なります。

## ファイルの履歴をたどる

再び `hub.rocks` が読める場所で、基点以前の履歴を補います。編集後の版はすでに端末にあるので、そこから親をたどれます。

```bash
dev fetch-history hub.rocks "$base" docs/guide.md --depth 8
dev file-log "$rev" docs/guide.md --depth 8
```

`events` の `parent.id` と `version.id` が変更前後の版です。`next` があれば、その `id` と `path` から続きを調べます。`fetch-history` は本文を取得しません。明示移動した版で `amend` によりメッセージだけを直した場合も、移動の由来を確認して旧パスをたどります。分割・統合や別の下書きを使う `amend` で途中に現れた名前からは移動を推測しません。古い版の `diff --text` に本文が足りないときは、対象の版ごとに `dev fetch-body hub.rocks "$base" docs/guide.md` のように補います。

## 差分を戻す・中断から再開する

`--db` が受信側、`sync-since` の直後が送信元です。受信側に完全な基点があれば、端末に `notes.txt` を取り寄せずに基点後の単一親の変更列を戻せます。

```bash
# 新しい本文を 1 件に制限。この例では complete:false で非ゼロ終了する
hub sync-since dev.rocks "$base" "$rev" pull-1 --max-blobs 1 > pause.json ||
  jq -e '.complete == false' pause.json
cat pause.json
```

`complete: false` による中断なら、同じ DB・基点・版・要求 ID で上限を外して再開します。別のエラーなら原因を確認してから再試行します。

```bash
hub sync-since dev.rocks "$base" "$rev" pull-1
hub tip main
```

正常終了と `complete: true` を確認します。**受信しただけでは `main` は進みません。** 完全な履歴を持つ相手から不足分を取得する `sync` でも、履歴全体の目録が転送上限に収まる必要があります。目録が大きすぎるときは、完全な基点からの単一親の変更列を `sync-since` で区間ごとに渡せます。[転送と履歴検査の制約・再開手順](p23-limits.md)を参照してください。

## レビューして採用する

`submit` で受け付けた変更を `batch` で候補にまとめます。`status` が示すのは提出の状態で、作業ファイルの状態ではありません。

```bash
hub submit main "$rev" review-1
hub status main review-1
hub batch main > batch.json
cat batch.json
candidate=$(jq -er .candidate batch.json)
hub candidate "$candidate"
hub diff "$base" "$rev" docs/guide.md docs/news.md --text
```

`included` に目的の提出が含まれ、候補の内容が意図どおりか確認します。競合で候補がないときは `conflicts` と `details` を確認し、採用に進みません。

`verify` は候補から指定したファイルだけを一時ディレクトリに展開して検査します。これはサンドボックスではありません。信頼できるコマンドだけを使い、保存される引数に秘密を含めないでください。

```bash
proof=$(hub verify "$candidate" docs/guide.md docs/news.md -- /bin/sh -ec \
  'grep -Fxq "Hello, world!" docs/guide.md && grep -Fxq Ready docs/news.md' | jq -er .)
hub proof "$proof"
hub adopt "$proof" publish-1
hub status main review-1
published=$(hub tip main | jq -er .head)
```

`adopted` に採用時の版と世代が入ります。検査に失敗した場合は以前の検査結果を使い回せません。採用前に `main` が進んだ場合は `batch` からやり直し、新しい候補を再検査します。

## オフラインで渡し、別の場所に復元する

両方の DB を同時に開けない場合は、完全な履歴を持つ側で新規ファイルに `send` し、受信側にそのファイルと版 ID を渡します。以下では同じ場所で別 DB に受信します。bundle は過去の内容も含み、暗号化も認証もされないため、信頼できる相手と媒体に限ります。

```bash
hub send "$published" release.bundle
copydb() { "$trasa" --db copy.rocks "$@"; }
copydb init
copydb receive release.bundle receive-1
copydb audit "$published"
copydb restore-all "$published" restored
cmp edit/docs/guide.md restored/docs/guide.md
cmp edit/docs/news.md restored/docs/news.md
cmp start/notes.txt restored/notes.txt

# 初稿の 1 ファイルだけを別の場所に取り出す
mkdir original
copydb restore "$base" original docs/guide.md
cat original/docs/guide.md
```

`restore-all` は新規ディレクトリ専用です。`restore` は既存のルートに指定ファイルを作り、既存ファイルを上書きしません。展開したファイルの権限は通常 `0600`、実行属性付きなら `0700` です。受信・復元で先端は動きません。作業を続けるなら `copydb branch next "$published"` のように開始する版を指定します。

## 作業を続けるときのコマンド

以下は上の手順とは独立した例です。`TASK` は作業名、`HEAD` と `GENERATION` は同じ `tip TASK` が返した版 ID と世代、`REQUEST` は新しい要求 ID に置き換えます。

| 目的 | 操作と注意点 |
|---|---|
| 参照先の文書も取得する | `dev discover hub.rocks HEAD docs docs/guide.md`。指定した版で `docs` の範囲内のリンクと `deps.list` を調べます。`deps.list` は1行に1パスで、空行と先頭の空白を除いて `#` で始まるコメント行を無視します。一般のビルド依存関係を解決する機能ではありません。 |
| 確認と記録をまとめる | `dev record-fast TASK HEAD GENERATION edit REQUEST '説明' docs/guide.md`。確認票を別に保存せず、指定した変更をその場で記録します。 |
| 同名ファイルの由来を区別する | `dev file-id HEAD docs/guide.md`。来歴が足りなければ、その版を持つ DB から `dev fetch-identity hub.rocks HEAD docs/guide.md` で補います。 |
| メッセージを直す | `dev rewrite TASK HEAD GENERATION REQUEST amend '新しい説明'`。旧版は残ります。`dev successors HEAD` で後継を確認します。 |
| 一つの記録を分ける・まとめる | 同じ `rewrite` の末尾を `split docs/guide.md` または `squash '説明'` にします。対象は単一親の作業先端です。分割では移動の両端を分けず、両方の版に変更を残します。 |
| 直前の履歴編集を取り消す | 新しい先端と世代を取得し、別の要求 ID で `dev rewrite TASK HEAD GENERATION REQUEST undo ORIGINAL_REQUEST` を実行します。他の作業の履歴は動きません。 |

履歴編集後に全履歴を渡すときは、前身や編集の根拠も含めて `send` → `receive` で交換します。分割の前半だけでなく最終版まで含む版を指定します。パスだけの取得は完全な履歴の代わりにはなりません。

`dev gc` は回収計画を表示するだけです。保全した複製で内容を確認し、適用する場合だけ `dev gc --apply TOKEN` に計画の `token` を渡します。対象は再構築できる検査キャッシュで、古い版や不要に見えるファイル本体を削除する機能ではありません。

## よくある間違い

- **未展開を削除とみなす**：`work-status` の `missing_from_view` は削除指示ではありません。削除は `check` の `--delete PATH`、移動は `--rename OLD:NEW` で明示します。どちらも実ファイルを削除・移動しません。
- **未取得を不在とみなす**：`missing` なら必要な版と経路を取得します。`absent` はその版に存在しないこと、`corrupt` は破損です。破損を未取得として扱わないでください。
- **応答が届かなかったので新しい要求 ID でやり直す**：同じ操作の再送では元の要求 ID と引数を使い、記録なら確認票とファイルもそのままにします。別の操作には新しい ID を付けます。

[設計と用語](architecture.md) · [共有先の運用と復旧](operations.md) · [概要](../README.ja.md)
