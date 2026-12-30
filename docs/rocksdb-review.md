# 独立レビューの記録

各担当は実装担当と別のエージェント。以下は担当の完了記録から対象と結果を転記したもの。引用は回答原文の抜粋。`completed` はレビュー作業の終了を表し、承認を意味しない。実行担当の試験・修正は[検証記録](rocksdb-verification.md)を参照。旧版読出し経路のレビューは[担当が作成した別紙](rocksdb-reader-review.md)に収録した。

## 1. 初回の実装差分：変更要求

`bcbcba0e-6c0d-492` / general-purpose / Review committed migration diff / completed（2026-12-30 06:04 UTC）。`b9f5377f75d069def9a88e75e51b041863e38c93` から `c83e8d31bc8d5fc4b848bd3bd8a801353201fe15` まで。対象は移行の網羅性、非破壊性、並行利用、互換性、依存。静的検査のみ。

> **Verdict: changes requested.** `git diff --check b9f5377..c83e8d31bc8d5fc4b848bd3bd8a801353201fe15` passed.
>
> - **High — WAL recovery can silently roll back acknowledged writes.** `src/kv/lease.rs:39–46` retains RocksDB’s default `kPointInTimeRecovery`. The pinned RocksDB 11.8.1 `options.h:427–441,1480` explicitly permits recovery before corruption. A damaged WAL could therefore lose receipts or policy revocations while reopening successfully. Configure fail-closed recovery.
> - **Medium — Linux musl build failure.** `src/kv.rs:39` calls `libc::renameat2` for all Linux targets, but locked `libc` 0.2.186 exposes that function only under Linux GNU, not musl.
> - **Medium — incomplete lab migration validation.** `src/migration.rs:98–132` ignores the decoded patch frontier. A correctly hashed first `patch` revision with an empty frontier passes import but fails `Lab::open` because `src/model_lab.rs:133–152,297–319` reconstructs and requires frontier `{1}`.
> - **Medium — queue scalability regression.** `src/queue.rs:223–240` materializes every historical submission, including adopted receipts, before filtering. The old partial index selected only pending submissions. This also affects `ready_batch` and managed preparation, increasing memory and lock duration with total history.
>
> No remaining SQLite dependency found in Cargo’s product, examples or Rust tests. No direct original-file overwrite found in the offline migration path.

実行担当の注記：引用中のlibc版番号は誤り。今回の `Cargo.lock` は `0.2.192`。この版で修正後の公開関数をmusl向けに型検査した。4件の対応は `32a8751`。

## 2. 修正4件の再検査：追加の変更要求

`6df8d6ef-ea22-485` / Reviewer / Recheck four review fixes / completed（2026-12-30 06:11 UTC）。対象 `32a8751010c5519f3fc4d48f69dc02747ba910e1`。Git差分にはアクセスできず、対象版のソースと依存の静的検査のみ。

> **Verdict: request changes.** Two gaps remain in the scoped fixes.
>
> 1. **High — WAL recovery can still silently lose acknowledged writes.** `src/kv/lease.rs:46–47` enables absolute consistency and manifest verification, but bundled RocksDB 11.8.1 explicitly excludes the active WAL from manifest size tracking (`rocksdb/include/rocksdb/options.h:665–668`). Truncation at a complete record boundary can therefore look like clean EOF.
>
> 2. **Medium — pre-index RocksDB stores silently hide pending submissions.** `src/queue.rs:238` reads exclusively from `pending_submissions`, while `src/kv.rs:253` still accepts format 3 without checking index availability. A store created by the preceding implementation can retain pending receipts that never appear in batches.
>
> **Other requests appear resolved:** Linux uses the no-replace syscall with constants available in pinned musl libc (`src/kv.rs:37–48`); legacy patch import replays and validates causal dependencies in sequence order (`src/migration.rs:195–208,578–581`); fresh and imported stores maintain the pending index atomically and avoid adopted-history scans during batching (`src/queue.rs:154,238,425–435`; `src/migration.rs:399,481–498`).

追加2件の対応は `4573101`。WALを完全なバッチ境界で切り詰める試験と、保留のある合成DBで試作版識別子を拒否する試験を追加した。試作版バイナリの再ビルドはしていない。

## 3. 同期記録・試作版の拒否：対象範囲で阻害要因なし

`d4f31a3c-97dd-497` / Reviewer / Review recovery watermark safeguards / completed。対象 `4573101668faac977ae2c1fc3429d5019c599466`。担当の結果：

> **Verdict: No concrete blockers found in the inspected source.** Both preceding issues appear addressed.
>
> - **WAL truncation:** `src/kv.rs:204–225` and `src/kv/lease.rs:26–60` persist an independent acknowledgement watermark and reject recovery below it.
> - **Prototype rejection:** `src/kv.rs:25,255` requires the new indexed-format header before opening RocksDB.
> - **Creation, conversion, checkpoint and recovery:** The watermark lifecycle and pending-index verification appear consistent, including checkpoint publication (`src/kv.rs:594–605`).
>
> Checked against locked `rocksdb 0.25.0` and `librocksdb-sys 0.19.0+11.8.1`.
>
> **Limitation:** Bash was unavailable, so I inspected files at the requested HEAD rather than verifying the exact committed diff. No tests, writes, or network operations performed.

## 4. 旧版を使う変換経路

`35ac14c8-d12f-454` / general-purpose / Record independent conversion findings / completed。対象 `94c54772c93c06ba4301df05e6ca400cafcf3d5d..b4218fd3eb65eef3fea8c2ec154a0407ce9d70e4`。初回の判定は条件付き適合。readerの由来・ヘッダーの照合・移行手順の3点と、試験の不足を指摘。`3332e082685820c7379dbda6eb25bbabefc0be18` と手順書で対応。[独立レビュー結果](rocksdb-reader-review.md)を参照。
