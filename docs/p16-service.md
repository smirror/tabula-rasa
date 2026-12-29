# P16 常駐する共有先（初期経路）

`37d94d4`。[主体と権限](p18-contract.md) を共有先のSQLiteに置く。通常のCLIとcoreで使用可能。試験用に隔離した新規DB・ループバック限定、P13単発経路との同時書込みは認めない。実環境に配備しない。

- 共有先ローカルで `--db HUB fingerprint CLIENT.pem` の値と安定した主体名を対応づけ、`--db HUB hub-policy POLICY.json` を実行。例は `tools/p16_service.py` の `Lab`。`members` は主体ごとに `leaves` と `grants`、`rule` は [P16の組込み規則](p16-reuse.md)。提出者と運用者は分ける。更新も同じコマンド。過去のleafは他人に移せず、内容を元に戻しても改訂番号は進む。旧ローカル票は所有者を後付けできない。
- `--db HUB serve-hub --ca CA --cert SERVER --key KEY` が1行目に待受アドレスを通知。鍵は所有者のみ。接続ごとにTLS 1.3・専用CA・leaf・現行の改訂と権限を確認。1接続1操作、同時16ワーカーまで。30秒の接続・要求制限、転送5分、Hub応答8MiB上限。満杯時は追加接続を閉じる。切断後は元票で照会し、処理の未実施を仮定しない。
- `--db LOCAL remote --addr ADDRESS --name localhost --ca CA --cert CLIENT --key KEY --peer SERVER` の後に `hub tip`、`fetch VERSION PATH...`、`push BASE VERSION DELIVERY`、`hub submit VERSION REQUEST [--after hub/OWNER/REQUEST]`、`hub status REQUEST`。ローカルのオフライン記録はP15までと同じ。受信は受理ではなく、受理は採用ではない。所有者は認証済み主体、内部キーは `hub/主体/短名`、対象はmain。名前や作成者を本人性の根拠にはしない。
- 運用者は `hub prepare [--limit N]`、`hub check CANDIDATE [--prior PROOF]`、`hub publish PROOF REQUEST`。競争に負けたら `hub retry PROOF` で新候補を作り、再びcheckとpublish。端末の任意コマンドは引数にも通信形式にもない。管理下の候補と成功票だけが公開対象。受付所有、権限と規則の改訂、最新試行、対象先端と世代、完全性、依存、元票の未採用を確認する。`Repo::write` が書込ロック獲得後に同じ改訂であることを要求するため、事前の認可と確定の間の変更も失敗する。

## 試験と費用

```sh
cargo build --locked --offline --release --bin tabula-rasa
python3 -B tools/p16_service.py target/release/tabula-rasa
cargo build --locked --offline --release --features hub-trials --bin tabula-rasa
TABULA_TRIAL_STATS=1 python3 -B tools/p16_service.py target/release/tabula-rasa
TABULA_TRIAL_STATS=1 python3 -B tools/p16_race.py target/release/tabula-rasa
```

`hub-trials` だけがローカル管理下の停止点とVFS計測を有効にする。通信からは設定できない。初期実行ファイルは `target/p19/hub-initial/{normal,trials}`。`target/p19/hub-normal.json` 通常releaseの同一ホスト実TLS（1試行）でCLI成功要求別の中央値は、提出27.50、準備26.83、検証27.94、採用27.37、照会27.44 ms。プロセス起動とTLS込み。性能の勝敗をこの1回で判定しない。

`target/p19/hub-service.json` は計測版で45成功交換、クライアントTCP送101091 B、受104120 B（失敗・応答喪失分を含まない）。A/B/Cの異なるDBに保存した本文は7/4/4 B、運用者2名は0 B、無関係な1MiBは渡していない。3件採用、同一箇所1件は保留。受理応答喪失後の照会・再起動・再送、未完TLS中の別端末の提出、旧証拠拒否、同一先端での異なる候補、再検証と採用、保留中の独立採用、全体復元を確認した。

`target/p19/hub-race.json` では3提出のCLI実行が27.36 ms重複。検証を永続的な試行開始後に止めた状態でも、別運用者が新たに3件を検証、2端末の採用競争で1件だけが確定。遅れた検証を完了させても古い候補は拒否。再起動後に元票3件が同じ1版を指した。別実機での試験ではない。`hub-core2.txt` の認可・再送等6試験も合格。P17の遠隔回答はこの時点では未実装。
