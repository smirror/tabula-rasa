# 管理共有先（Hub）の運用

**隔離した実験用データとループバック専用。** 同じホストでも共有先・提出者・運用者の RocksDB ディレクトリと秘密鍵を分ける。端末には共有先 DB を開かせず、管理中は単発転送の `serve-once` や管理外の書込みを併用しない。対象は `main` のみ。ローカル操作は[使い方](usage.md)、保存・統合の仕組みは[設計](architecture.md)を参照。

## 管理者：証明書と方針を登録する

専用 CA でサーバー用と端末ごとのクライアント用の証明書を発行し、安全な経路で配る。発行・更新は CLI の外で行う。TLS 1.3 の相互認証に加え、端末はサーバー名と公開リーフ証明書（`--peer`）、共有先は登録済みの端末リーフを照合する。

- `--ca` は CA 証明書、`--cert` は自分のリーフを先頭とする証明書列、`--key` は自分の秘密鍵。いずれも PEM。鍵は所有者だけが読める通常ファイル（例：0600）にし、相手や作業ツリーには渡さない。
- 以下は `tabula-rasa` と `jq` を PATH に置き、共有先・提出者・運用者それぞれのディレクトリとシェルで実行する。エラー時は次に進まない。`--db` にはローカルのディレクトリを指定し、共有先は未使用のパスに `init` する。`init --terminal` の DB は受信時の帰属台帳を持たず、共有先に昇格できない。

```sh
h() { tabula-rasa --db hub.rocks "$@"; }
h init
h fingerprint alice.pem
h fingerprint ops.pem
```

`policy.json` の山括弧部分をそれぞれの出力値（小文字の16進64桁、引用符は一組だけ）に置き換える。この例の組込み規則は `check` というファイルの存在と非空を要求する。端末から任意の検査コマンドは送れない。

```json
{
  "rule": {"required": ["check"], "version": "1", "environment": "default"},
  "members": {
    "alice": {"leaves": ["<alice.pemの指紋>"], "grants": ["read", "submit", "answer"]},
    "ops": {"leaves": ["<ops.pemの指紋>"], "grants": ["read", "verify", "adopt"]}
  }
}
```

`read` はストアの閲覧権で、選択取得はパス単位の秘密保護ではない。`submit`（送信・提出）や `answer`（本人の回答・修正）と、`verify`（選択・検証）や `adopt`（採用）は同一主体に混在させられない。明示しない操作は拒否される。

```sh
h hub-policy policy.json
h serve-hub --ca ca.pem --cert hub.pem --key hub.key --bind 127.0.0.1:0
```

`hub-policy` は共有先ローカルで方針全体を置換し改訂番号を返す。`serve-hub` は常駐する。標準出力の先頭行の JSON `address` を両端末の `addr` に設定する（例：`addr=127.0.0.1:54321`。実際に表示されたポートを使う）。以下はサーバー証明書の SAN が `localhost` の例。

## 端末：接続し、提出から採用まで確認する

提出者は `who=alice`、運用者は `who=ops` としてそれぞれ実行する。`connect` は `hub tip` で閲覧を確認し、証明書・鍵の絶対パスとサーバーの指紋を `local.rocks.connections/origin.json` に保存する。鍵そのものは複製しない。

新規の設定先は、実際のDBディレクトリ名に `.connections` を付けた隣のディレクトリ。`--db` の末尾の `/` や `/.` で設定先は変わらない。旧版がDB内に作った `.connections` または `..connections` だけがある場合はその場所を使う。異なる設定先が併存したら `--update` も含めて停止する。サービスとCLIを止め、設定を両方退避し、接続先と証明書を確認して正規の設定先に集約してから再開する。自動で統合・削除はしない。

```sh
t() { tabula-rasa --db local.rocks "$@"; }
t init --terminal
t connect origin --addr "$addr" --name localhost --ca ca.pem \
  --cert "$who.pem" --key "$who.key" --peer hub.pem
t via origin hub tip
```

**提出者**：空の `main` に `check` を追加する例。`pin` は指定パスの存在・不在と必要な本文を取得し、新しい作業名と固定票を作る。ファイルの展開や既存作業の上書きはしない。基点 `base` と記録後の `head` を区別する。固定票はオフラインでも読め、記録後も変わらない。

```sh
t pin origin edit check
base=$(t pinned origin edit | jq -er .head)
mkdir w
printf 'ok\n' > w/check
t check edit w check > checked.json
t record checked.json w record-1 'add check' check
head=$(t tip edit | jq -er .head)
t via origin push "$base" "$head" delivery-1 > delivery.json
jq -e '.result.complete == true' delivery.json
```

転送の完了を確認したら、同じ提出者が次を実行する。

```sh
t via origin hub submit "$head" job
t via origin hub status job
t via origin hub inspect job
```

**転送完了は受理ではなく、受理は採用ではない。** `via` の応答は `result` を見る。本人は短名 `job` で照会し、運用者には `submission.request`（ここでは `hub/alice/job`）を渡す。先行票が必要なら提出時に `--after hub/alice/first` のように指定する。同じ主体の同じ短名を別の版や依存に使い回さない。

**運用者**：`ready` の票を選ぶ。`result.candidate` を `candidate` に、検証成功時の `result.proof` を `proof` に設定する。候補なし・検査失敗なら次へ進まない。

```sh
t via origin hub select hub/alice/job > selected.json
candidate=$(jq -er .result.candidate selected.json)
t via origin hub check "$candidate" > verified.json
proof=$(jq -er .result.proof verified.json)
t via origin hub publish "$proof" publish-1
```

一括選択は `select` の代わりに `hub prepare --limit 16` を使い、`included` を確認する。上例の運用者なら単票の3操作を `t via origin hub settle hub/alice/job settle-1` にまとめてもよい。最後は**提出者**が `t via origin hub status job` の `result.adopted` で採用版と世代を確認する。`adopted` が `null` なら未採用、`result` 自体が `null` なら本人の受付票は見つかっていない。作業ファイルは自動更新されない。

## 提出者：保留と検査失敗を切り分ける

`t via origin hub inspect job` の `result.state` を見る。`adopted` は決着済み、`ready` は選択可能。`waiting` は `after` と `reason` を確認する。未着の先行票は物体の欠損ではない。未回答の票を残して独立な票を処理できる。

自動選択の `prepare` は、同じ規則の現行試行で失敗した候補を再び作る最後の票を `deferred` に回し、後続の独立した票を検討する。`deferred` には件数上限による繰延べも含む。共同候補の失敗を個々の票の不合格とはみなさない。依存票は先行票が満たされるまで待つ。明示的な `select` で再検査できる。分けて作り直した候補を含め、採用にはその候補に対する検証が必要。

- `conflict`：`conflict.paths` の基点・左右の本文、属性、ファイル ID、移動を比較し、`conflict.id` を `ticket` にする。下例は `check` を `ok` と改行のバイト列にする回答。`null` は明示削除で、未取得とは異なる。関連する移動元・先などは一組で回答する。
- `failed`：`failures[]` の各 `candidate` と `scope` を照合し、対象の失敗候補を `failed` にする。本人の編集・回答に帰属する検査入力だけを修正できる。範囲が空、または共同候補で帰属が曖昧なら、運用者に単票での切り分けを依頼する。

```sh
# conflict の場合だけ
t via origin hub answer job "$ticket" '{"check":{"data":[111,107,10],"executable":false}}'
# failed で check が scope にある場合だけ
t via origin hub correct job "$failed" '{"check":{"data":[111,107,10],"executable":false}}'
```

回答だけでは公開されない。回答後は再選択し、修正後は `correct` が返す**新しい候補**を運用者が `check` → `publish` する。先端が動いたら再照会する。同じ改訂で判断条件が変わらない回答だけが再利用される。

## 障害・失効時の対応

- **接続拒否**：待受アドレス、CA、SAN と `--name`、固定したリーフ、鍵と接続設定の所有者・権限、現在の割当てを確認する。再起動でポートが変わったら同じ `connect` に新アドレスと `--update` を指定する。サーバーのリーフ変更は `--update` できない。新証明書を別経路で確認し、新しいラベルで登録する。
- **切断・応答喪失**：未実施と決めつけず `status`、回答なら `inspect` で確認する。`complete:false` の転送や応答不明の提出・公開は同じ主体・入力・要求名で再送する。採用時は先端・全対象票・再送結果が一括確定する。現行権限があれば改訂後も確定済みの `publish` / `settle` の正確な再送で結果を取得できる。
- **先端競争・検査中断**：先端や世代が変われば旧証拠では採用できない。運用者が `t via origin hub retry "$proof"` で再合成するか再選択し、新候補を検証する。再検証を開始した時点で以前の成功は使えない。公開には最新試行の成功、完全性、依存、未採用、権限の再確認が必要。
- **`Error: hub needs`**：非ゼロ終了。続く JSON の `operation`、`boundary`、`kind`、`object`、該当時の `version`・`prefix` を確認する。通常の作業系列なら保有する提出端末から `t via origin push "$known_base" "$affected_head" repair-1` で補い、元の操作を再試行する。不足は一件ずつ判明し得る。内部統合や管理証拠を通常の `push` で直せるとは限らない。候補・証拠は再選択・再検証し、必要なら停止して保全コピーを調べる。欠損・破損で失効した試行は物体を戻しても復活しない。
- **端末証明書の更新・失効**：管理者が同一主体の `leaves` に新指紋を登録し、旧指紋を外して `hub-policy` を再適用する。旧リーフでは照会・再送も不可。新リーフで元票を引き継げる。過去のリーフは別主体に移せない。主体名も他人に再利用しない。方針は同じ内容に戻しても改訂が進み、書込み確定前にも改訂を照合する。旧判断・旧検証成功は復活しない。権限を失った保留票は他人に移らず、既に渡したデータは回収されない。

## 形式と保全

新規 DB は RocksDB v3（`sync-wal`）、交換用 bundle は `TABULA02` / `TABULA03`。SQLite ファイルや未対応の試作形式は開かず、`init` も既存先を上書きしない。対象の SQLite v2 は[移行手順](migrate-v2.md)に従って新規パスに変換する。既存の `sync-floor` は自動変換しない。切替方法は[保存形式・同期境界](rocksdb-format.md)を参照。bundle 自体に認証・暗号化はなく、`pull` や bundle による履歴取得は方針・受付票・検証結果を含む共有先のバックアップではない。

v3 の両形式は WAL と `TABULA-ACK` を同期する。導入前のストアは初回に復旧用メタデータを追加するため、更新前にディレクトリ全体を退避し、旧バイナリを併用しないこと。書込みエラー時は全ハンドルを閉じる。再度開けた場合は同じ要求 ID・同じ内容で結果を確認する。バッチ通番や応答済みの下限を照合できず開けない場合は、更新を止めたまま原本を保全する。DBの一部や `TABULA-ACK` だけを差し替えて起動しない。

使用中の DB は移動・コピーしない。全サービスと CLI を停止してディレクトリ全体を保全するか、書込みを止めて `Repo::checkpoint` で未使用のパスに複製する。開けない場合も WAL などの内部ファイルを削除・編集しない。接続設定と参照先の資格情報も権限を保って別途管理する。復旧時は隔離した複製で先端・元票・最新の失効状態を照合してから待受を再開する。電源断・媒体故障に対する耐久性や、唯一の保有データを失った場合の復元は保証しない。

[概要](../README.ja.md) · [ローカルでの操作](usage.md) · [性能と測定範囲](performance.md)
