# RocksDB保存形式と旧版の対応表

基準は `b9f5377` のv2。リポジトリのパスは単一ファイルからRocksDBディレクトリに変わる。オブジェクトと受理票が参照する既存のJSON文字列やバイナリは、再エンコードせず値として保存する。旧テーブル名を名前空間とし、キー欄は文字列の列（数値は10進表現）、値は単一のJSON値か表の順のJSON配列。`?` はnull許容、完了フラグはbool。生オブジェクトのみ別のバイナリ表現。存在しない任意のテーブルは空。接続固有の一時セッションは移さない。

|名前空間|キー（順序どおり）|値|
|---|---|---|
|meta|format / actor / delivery / epoch / bound / submission_seq|個別に3 / actor文字列 / 配送台帳ありbool / integrity_epoch整数 / object_bound整数 / 最大のsubmissions.rowid整数|
|objects|id|kind + NUL + data（生バイト）|
|refs|name|Tip構造体 `{head,generation}`|
|operations|actor,request|[payload,result]|
|certified|id|[kind,epoch,prefix?]。`commit:moves-v1` は書換えを含まない祖先の完全性と移動の検査結果。取消しに関する許可ではない。|
|inverse_checked|id|[epoch,予約ID集合のダイジェスト]。通常の祖先に予約元がないことを検査したローカルキャッシュ。予約集合やepochが異なるときは使わない。|
|submissions|target,request|[payload,adopted?,rowid]|
|pending_submissions|target,request|未採用の提出だけのrowid。旧版の部分索引に相当し、受理・採用と同じ書込単位で更新|
|rewrites|id|書換えオブジェクトに限りtrue。旧版のby_kind索引に相当|
|queue_blocked|target,request|[payload,context]|
|identity_intents|id|data|
|decision_file_v2|version,path|[epoch,file_id,birth,bytes,binding]|
|resolutions / hub_decisions|comparison|decision|
|failed_checks|candidate|inputs（複数の独立した失敗は文字列の配列）|
|recheck_success|candidate|失敗歴のある候補の再検証索引。成功の手掛かりは `[attempt,proof]`、同一試行の重複は `[attempt,null]`、該当なしは null。候補選定時に現行試行、`proof_attempts` と証明本体を照合する。採用の権限は与えない。旧版で未記録なら対応表を走査する。|
|check_attempts|candidate|attempt|
|proof_attempts|proof|[candidate?,attempt?]|
|hub_attempts|candidate|[proof?,attempt?,generation?,incomplete]|
|hub_owners|request|[owner,payload]|
|hub_candidates|id,revision|answers|
|hub_failures|candidate,revision,request|[attempt,scope]|
|hub_proofs|id|[revision,verifier]|
|hub_policy|target|[revision,data]|
|hub_leaves|leaf|principal|
|hub_deliveries|version|sender?|
|remote_pins|task|[label,peer,head,generation]|
|incoming_edits|id|data（バイトの配列）|
|deliveries|sender,request|[manifest,complete]|
|series_requests|sender,request|[base,head,done]|
|lab_mode|なし|mode|
|lab_revisions|seq|[hash,body（バイトの配列）,depth]|
|lab_derived|seq|root|

## 旧版の操作と移行境界

- `store.rs` のidentity、objects、refs、operations、submissionsと `cert.rs` の更新トリガーが基礎。初期化は別ディレクトリで完了してから公開。通常のrecord、rewrite、採用では先端・世代・受理票を同一トランザクション内で再検査し、追加オブジェクトと一括で同期する。重複は元の内容を検査し、同じ要求には保存済みの応答を返す。
- `hub` の認可改訂・所有者・試行・証明、`queue` の保留順、`resolve` の判断は旧DBの行を上表に対応付ける。`sync` のチェックポイントと完了フラグは別の再開境界なので途中状態も維持する。部分複製から配信元を復元しない。オブジェクトの破壊的変更では証明epochを更新し、安全側の件数上限を維持する。
- `remote_cli` の外部設定ファイルはDB外のまま。`model-lab`、通常テスト、Cargoのexamplesにも直接SQLと単一ファイルの複製があり、保存APIとチェックポイントに移す。`Cargo.toml` のbundled版依存を外す。旧計測の `experiments/storage/`、`tools/p*` の旧形式データ加工・VFS計測、過去の結果文書は当時の版に対応する資料として隔離し、現行版の動作確認には使わない。

## 同期・並行利用と復旧

`init`、`init_terminal`、[v2 からの移行](migrate-v2.md)、通常 DB の `Repo::checkpoint` は、`TABULA` に `Tabula Rasa 3; pending-index; sync-wal`（末尾LF）を記して公開する。初回のディレクトリ公開時には引き続き `sync_all` を行う。

`rocksdb` 0.25.0、WAL有効、`set_use_fsync(true)`、`WriteOptions::set_sync(true)` を使う。両形式ともMANIFESTでWALを追跡・検証する。障害時にログを捨てたり修復を自動実行したりせず、原本を保全して復旧方針を確認する。

プロセス内でエンジンを共有し、各 `Repo` は別々の未確定変更と認可セッションを持つ。点読みと範囲走査はそれぞれ直近の応答境界を通過した RocksDB スナップショットを取得する。WAL や ACK の同期中は直前の確定版を読み、途中の書込みを見せない。走査中に新しい版が確定しても、同じ走査の中で版が混ざることはない。独立した複数の読取りをまとめて保証するものではなく、複数キーの照合にトランザクションを使う処理は引き続き更新と同じゲートを取る。書込エラーなら共有中の全ハンドルで処理を止める。全ハンドルを閉じて再度開き、同一要求ID・同一内容で結果を確認する。タイムアウトは成功の証拠ではない。再送時の受理票の照合と障害試験用のフックは両形式で共通。電源断や媒体故障に対する耐久性は保証しない。

**両形式の応答境界**：論理的な変更と復旧用の通番を同じ `WriteBatch` に入れ、WAL 同期後にストアディレクトリ内の独立ファイル `TABULA-ACK` を更新する。内容は通番とそのビット反転値（各 big endian u64）。一時ファイルの同期、原子的な置換、ディレクトリの同期まで終えてから成功を返す。空のトランザクションや同一要求の再送では通番を消費しない。これはバッチ単位の境界であり、ローカル記録、受領、提出の受理、検証、採用は[別の成功状態](architecture.md)。受領完了が採用を意味することはない。

macOS では両形式とも `TABULA-ACK` の一時ファイルと置換後の親ディレクトリに通常の `fsync` を使う。復旧時に置換済みの ACK を確認した後のディレクトリ同期も同じ。`F_FULLFSYNC` によるデバイスキャッシュの排出は要求しないため、電源断時に失われる書込みが増える可能性がある。プロセス停止からの復旧と電源断への耐久性は別の保証である。他の OS の ACK、初回公開、旧形式の `TABULA-SYNC` の同期には引き続き `sync_all` を使う。WAL の同期設定は変更しない。

提出では検証済みの証明を最大4,096行ずつ確定し、末尾を受領票と同時に書く。先に残った証明だけでは提出済みにならない。受信は本文をまとめて保存し、読み待ち中は書込みロックを保持しない。検証は実行前に以前の成功を失効させる。管理下での検証成功時は証明の保存と登録を一括で確定する。

**通番の検査**：先端や最新番号だけでは、後のバッチが残った場合に途中の欠落を検出できない。[復旧処理](../src/kv/recovery.rs)は内部キー `\0receipt-v1/` と1バイトのスロット番号に、通番とバッチ末尾のRocksDBシーケンス番号を保存する。スロットは64個の循環利用で、63バッチごとに次の書込みの前に全体のフラッシュ完了を待つ。再利用で上書きされるバッチは既にSSTに反映されている。復旧用キーは論理状態のダイジェストには含めない。

所有権を取得するたび、書込み用に開いてログを整理する前に読取り専用で照合し、書込み用に開いた後も再検査する。直近最大64件の通番が連続し、最新シーケンスも一致する必要がある。DBの通番が `TABULA-ACK` と一致すれば利用できる。1件だけ先なら、WAL同期後から応答までに停止した可能性がある。新たなバッチは作らず、フラッシュ後に `TABULA-ACK` を追い付かせてから再送を受け付ける。DBが古い、2件以上先行、通番の抜け、検査情報の片側だけの欠落や破損がある場合は通常利用を拒否する。原本を保全し、別の検証済みコピーと履歴・先端・世代・受理票を照合する。

応答に失敗しても、その書込みが取り消されたとは限らない。ACK 置換に失敗したハンドルで後続の書込みやバックアップを続けない。再オープン時に完全な先行バッチを復旧した場合、コミットと同時に記録した最初の受領者や、隔離端末の通常領域との重複を示す保護記録も復旧する。別の受領者からの再送で帰属を上書きしない。

**導入前のv3**：更新前に書込みを停止し、ディレクトリ全体を退避する。通番と `TABULA-ACK` の両方がない既存ストアは、最初に開くときに復旧用メタデータを追加する。初期化中の0を同期し、基準状態と最初の通番をSSTに反映してから1を同期する。導入以前の損失を遡って検出する仕組みではない。以後は旧バイナリや他の書込み手段を併用しない。DBと検査情報の同時巻き戻し、SSTの任意の破損、稼働中の外部変更、電源断や媒体故障までを検出・復元する保証はない。バックアップや全履歴の `audit` の代わりにはならない。

**新規・移行先・チェックポイントの `sync-wal`** は `TolerateCorruptedTailRecords` を使う。書込み途中の停止で末尾が未完なら、完全なバッチまで復旧し、上記の検査に合格した場合だけ再開する。設定だけで未完の追記と保存済みデータの異常を区別できるとはみなさない。旧形式専用の `TABULA-SYNC` と `CLOCK` は更新しない。

**既存の `sync-floor`**（`e371c2d` の `TABULA` は `Tabula Rasa 3; pending-index; sync-floor`、末尾LF）は自動変換せず、復旧には引き続き `AbsoluteConsistency` を使う。下限の検査・更新も従来どおり。各バッチに専用キー `CLOCK`（`\0batch`）と単調増加する番号（書込前の最新シーケンス番号+1、big endian u64）を含める。論理状態のダイジェストには含めない。WAL同期後、この番号とビット反転値を一時ファイルに書き、ファイル同期・`TABULA-SYNC` への原子的な置換・ディレクトリ同期を終えてから成功を返す。バッチごとに追加の同期コストがかかる。再開時、DBがこの下限より古ければ利用を拒否する。DBだけが先行していた場合は復旧・同期後の番号を下限に反映してから再送を受け付ける。DBと下限の両方が過去の状態に置き換わった場合までは検知できない。

新形式に切り替えるには、書込を停止し、現行版のローカルハンドルから `Repo::checkpoint(&new_path)` で未使用のパスに複製する。管理セッションに束縛したハンドルは、`Session` を破棄しても物理コピーや論理バックアップに使えない。既存先は上書きしない。専用の CLI オプションはない。原本の論理状態は変わらず、複製に旧 `CLOCK` が残っても新形式では無視する。複製を開いて先端・履歴・受理票を原本と照合してから切り替える。`e371c2d` のバイナリでは新形式を開けない。チェックポイントは複製元の通番を新しい `TABULA-ACK` に保存し、複製側で公開前に確認する。`TABULA-ACK` や `TABULA-SYNC` を手動で削除したり、`TABULA` を書き換えたりしない。

開発中の未公開試作形式は誤って保留を無視しないよう拒否する。旧版v2の保全コピーから新規パスへ再変換すること。

RocksDBを直接開くプロセスは同時に1つだけ。公開ディレクトリには形式と所有権ロック用の `TABULA`、他プロセスの待機通知用の `TABULA-REQUEST` がある。所有者は通知を確認し、処理中のトランザクションを終えてからDBを閉じて次に渡す。要求ロックと所有権ロックの取得には合計15秒の待ち上限がある。通信中や外部検査中にも別プロセスから権限を更新できる。改訂は確定時にも再確認する。ローカルのファイルロック・置換禁止renameを提供するファイルシステムが前提。DBの使用中は移動、コピー、内部ファイルの編集・削除をしない。

## P26: 固定専用領域を持つ端末（明示選択のみ）

`init --terminal --offline` は外側 `TABULA` に `Tabula Rasa 26; isolated-terminal; sync-wal`（末尾 LF）、内部 `meta.format` に 26 を持つ新規端末を作成する。通常 v3 に列を足す移行ではない。配信台帳なし、`offline_state/ledger` 必須。`offline_objects` と `offline_promoted` は通常の読み書き先と独立し、同じハッシュが通常領域に入れば永久保護する。端末のチェックポイントと論理復元は形式を維持する。復元時だけ、復元証拠 `TABULA-RESTORED` に別途保管したダイジェストと復元後の物理世代を記す。これは通常の WAL 検証や実体の再照合に代わるものではない。旧版に戻す場合も原本を改変せず、[検証付き退避](p26.md)を用いる。

形式 26 の WAL・`TABULA-ACK` の同期と復旧は通常の `sync-wal` と同じ。論理バックアップには、どの形式でも `inverse_checked` と `recheck_success` を含めない。`inverse_checked` は復元後に必要に応じて再構築する。一次情報の `meta.epoch` と取消し予約元は引き継ぐが、物理世代と復旧証跡は復元先のものを使う。

`recheck_success` は公開前の索引再構築時に失敗歴と証明の対応から作り直す。新しい試行を開始した時点で古い成功は使えない。対応のない進行中の試行は保留のまま番号を変えず、発行済みの現行証明が失われていれば、その欠損を観測したときに該当試行を失効させる。現行の対応が複数ある候補は一つを選ばず、候補選定時にエラーとする。旧版の証明を初めて読み、現行試行の対応を補完した場合は、その候補の索引を無効化し、次回の選定で重複を含めて再確認する。

## 内部インターフェイス

`Repo.db` と `crate::kv::Transaction<'_>`（DBにDeref）で共通の操作を提供。すべて `anyhow::Result`。引数の先頭は `table: &str, keys: &[&str]`、`scan` はキーの先頭部分で検索、全件は `&[]`。`get::<T>` は `Option<T>`、`required::<T>` は `T`、`contains` はbool、`put`（置換）、`insert`（既存なら失敗）は末尾に `&impl Serialize` を渡して `()`、`delete` はbool。`scan::<T>` は `Vec<(Vec<String>,T)>`（完全なキーと値）。`is_autocommit()`、`unchecked_transaction()`、`commit()`、`rollback()` は既存と同じ。トランザクション外の書込も同期する。`object(id)` は `Option<(String,Vec<u8>)>`、`object_ids(kind: Option<&str>)` は `Vec<String>`、`remove_object(id)` はbool、`replace_object(id,kind,bytes)` は `()`（破損試験用）。物理保管とオブジェクトの派生索引・epochは保存層の責任。`checkpoint(path: &Path)` は新規パスへの複製。通常の更新は `Repo::write` で囲み、読み出した世代と受理票を検査してから、変更を単一の同期WAL付きWriteBatchで公開する。
