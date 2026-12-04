# 互換性・検証ノート

この文書は、RustWindowsMenu (`rwm`) の **検証環境・互換性マトリクス・計測条件・既知の制限・緊急停止と復旧手順** をまとめたものです。
未検証の項目を「動作する」と書かないことを方針とし、各行に「確認方法」と「結果 (実測 / 未検証)」を明記しています。

- 記録日: 2026-12-04
- 対象バージョン: `v0.4.1` / 共有メモリ ABI `v3` / コミット `86865c9` + Issue #1 の変更
- 日本語の正本です。README (英語) からは本ファイルへリンクしています。
- 常用導入するかどうかの判断は [adoption-decision.md](adoption-decision.md) に記録しています。

---

## 1. 検証環境

| 項目 | 値 |
|---|---|
| OS | Windows 11 26H2 (build 26300) |
| シェル | Windows Explorer (クラシックメニュー有効, `menu_show_delay_ms = 400`) |
| CPU | この PC の実機 (ベンチマーク値はこの環境のもの) |
| Rust | `rustc 1.100.0 (0ef1bc386 2026-11-09)` |
| ビルド | `cargo build --release --workspace` (特に断りが無い限り release) |
| ドライブ構成 | C: 固定 NTFS (検証対象), D:/E:/F:/G: 固定 NTFS, リムーバブル無し |
| OneDrive | `C:\Users\teni2\OneDrive` (ローカル NTFS 上のフォルダー) |
| ネットワーク共有 | 実共有は未作成。UNC は `\\localhost\C$\apps` (管理共有) で確認 |
| 検証した機能 | `rwm doctor` / `rwm status` / `rwm inspect` / `rwm bench` / フックのフォールバック分岐 (ユニットテスト) |

> 計測値はハードウェア・シェル拡張の構成・Explorer の状態に依存します。同じコマンドを同じ条件で実行すれば再現できますが、絶対値は環境ごとに変わります。

---

## 2. フォールバックの設計（前提）

`rwm` は「自前でメニューを組み立てられない・安全でない」と判断した時点で、Explorer 標準メニューに処理を返します。
この設計が壊れていないことを確認することが Issue #1 の中心です。

| 異常・非対応 | 既存の防御 | 自動テスト |
|---|---|---|
| ホスト (`rwm-host.exe`) が落ちた | 共有メモリの `host_pid` / `magic` を `Drop` で 0 にし、クライアント (`is_valid`) が即座に無効化。claim 失敗時はローカル構築 | `ipc_cache::tests::host_restart_reinitializes_open_mapping_and_recovers_dead_pid_lock` |
| 共有メモリの ABI / magic 不一致 | `is_valid()` が `ABI_VERSION` と `CACHE_MAGIC` を検査し、不一致なら `None` / 書き込み拒否 | `ipc_cache::tests::abi_and_magic_mismatch_reject_stale_clients` |
| Hook DLL の ABI / BUILD_ID 不一致 | `hookdll::probe` が `problems` を返し、`HookLibrary::load` が読み込みを拒否 | `hookdll::tests::abi_and_build_mismatches_are_explicitly_rejected` |
| CLI プローブのハング (IPC 相当のブロッキング) | Job Object (`KILL_ON_JOB_CLOSE`) で分離し、`WAIT_TIMEOUT` で `TerminateJobObject` して診断メッセージを返す | `probe::tests::timeout_kills_the_job_and_returns_phase_diagnostic` |
| IPC タイムアウト (ホスト無応答時の表示要求) | `SendMessageTimeoutW(25 ms, SMTO_ABORTIFHUNG\|SMTO_ERRORONEXIT)` が失敗したらローカル構築へ | **未検証** (フック側の `try_claim_host_show` は Explorer 内でのみ動くため、ユニットテストでは再現できない。手動確認は §8) |
| フック内 panic | `FAULT` ブレーカーが sticky trip し、以後すべて fail-open | `the_breaker_trips_on_the_first_panic_and_never_resets` (rwm-hook) |
| 想定外の右クリック (ヒットテスト失敗, 名前空間, 非ローカル FS, reparse point) | `Hit::Other` / `is_local_filesystem()` / 0 件・16 件超・16KB 超 / 選択取得失敗で `Fallback` | `shell::tests::network_and_unknown_drives_fall_back_to_the_native_menu`, `shell::tests::pidl_bytes_serialization_roundtrips_and_rejects_malformed` |
| ユーザーによる即時停止 | `%LOCALAPPDATA%\RustWindowsMenu\DISABLE_HOOK` の存在で `config.enabled` 相当を無効化 (`is_kill_switch_active`) | `settings::tests::kill_switch_disables_and_removal_restores_config`, `kill_switch_file_disables_the_hook_and_is_reported` (CLI 統合) |
| config.toml の破損 | 最大 1 秒間隔の `ConfigCache` が直前の正常値を維持。構文エラー時は上書きしない | `settings::tests::a_broken_edit_keeps_the_last_good_config_and_a_deleted_file_restores_defaults` |
| Explorer の再起動 | 5 秒ごとの sweep で TID を再走査し再フック (`SWEEP_TIMER`) | **未検証** (自動テストなし。手動確認は §8) |

---

## 3. 互換性マトリクス

「結果」列は **実測** と **未検証** を区別しています。未検証は「動かない」ではなく「この環境で確認していない」の意味です。

### 3.1 対象ビルド・選択状態

| ケース | 期待動作 | 確認方法 | 結果 |
|---|---|---|---|
| Windows 11 (26H2, build 26300) | 起動・メニュー構築・フォールバックが動く | `rwm doctor`, `rwm bench` | **実測**: doctor 全項目 OK、Shell probe 完了 |
| 単一ファイル選択 (ローカル NTFS) | 標準メニューと同一の項目集合 | `rwm inspect Cargo.toml`, `rwm bench Cargo.toml` | **実測**: cold 462.8 ms / warm p50 47.3 ms、MSIX 動詞 12 件を保持 |
| 複数選択 | 複数項目のメニューが標準と同一 | Explorer 上での手動操作 | **未検証** (UI 自動化を伴う実操作が必要。`rwm bench`/`inspect` は単一項目のみ) |
| フォルダ項目 | フォルダ用メニュー | `rwm inspect crates`, `rwm bench crates` | **実測**: 構築可 (詳細な warm 値は環境依存) |
| フォルダ背景 | 背景メニュー（新規作成・表示設定 等） | `rwm bench --background C:\apps\RustWindowsMenu` | **実測**: cold 469.7 ms、warm p50 41.6 ms / p95 726.2 ms（3 回中 1 回のスパイク。項目数が少ないため p95 が最遅値に一致） |
| デスクトップ背景 (`SHELLDLL_DefView`) | デスクトップ用背景メニュー | Explorer 上での手動操作 | **未検証** (`inspect`/`bench` はパス指定のみ。デスクトップはシェル名前空間) |
| 高 DPI / マルチモニタ | 正しい位置・スケールで表示 | 手動操作 | **未検証** |
| 日本語 UI / 英語 UI | 項目名のローカライズ維持 | `rwm inspect` の出力で確認 | **実測** (日本語項目名がそのまま返る) |

### 3.2 ストレージ・同期

| ケース | 期待動作 | 確認方法 | 結果 |
|---|---|---|---|
| ローカル固定ドライブ | 投機キャッシュ対象 | `rwm bench` | **実測** |
| OneDrive 同期フォルダー (`C:\Users\teni2\OneDrive`) | メニュー構築可。クラウド専用 (reparse point) 項目は先読みしない | `rwm inspect C:\Users\teni2\OneDrive` | **実測**: cold 1.240 ms / warm 0.128 ms。`process_work` は `is_local_filesystem()` と `has_reparse_point` で先読みを除外 |
| UNC パス (`\\server\share`) | **キャッシュせず Explorer 標準に委譲**。メニュー自体は構築できる | `rwm inspect \\localhost\C$\apps` | **実測**: 構築可 (cold 401.0 ms / warm 94.0 ms は Explorer 自身のコスト)。`is_local_filesystem()` が `DRIVE_REMOTE` を拒否するため RWM は先読みしない |
| リムーバブル (USB) | 先読み可 (`DRIVE_REMOVABLE`)、切断時は TTL/世代で無効化 | 実機での手動操作 | **未検証** (この PC に該当デバイス無し) |
| 削除済み・名前変更されたファイル | 古いキャッシュを使わない | ユニットテスト + 手動操作 | **実測 (テスト)**: 名前変更は PIDL 変化で別キー。同一名で作り直した場合は PIDL が同じになるため TTL (既定 8 秒) でしか区別できず、`shell.rs` のテストに明記 |

### 3.3 シェル拡張・パッケージ

| ケース | 期待動作 | 確認方法 | 結果 |
|---|---|---|---|
| MSIX パッケージ動詞 | 標準と同じ動詞集合 | `rwm bench` の `MSIX packaged verbs` | **実測**: 12 件 (ファイル/フォルダ), 4 件 (背景) |
| サードパーティ COM ハンドラ | 遅いものだけ計測し、必要なら `rwm handlers block` | `rwm bench` の `Slow handlers`, `rwm doctor` の `Blocked handlers` | **実測**: この環境では 0 件 (登録なし)。ブロック機構は `handlers` のユニットテストで確認 |
| クラシックメニュー有効 (`ClassicContextMenu=1`) | 標準メニューを維持したまま高速化 | `rwm doctor` の `Classic registry`, `rwm classic status` | **実測**: `enabled=true`, バックアップ有無を表示 |
| 管理者権限で動作する Explorer | 別整合性レベルのホストを検出し動作を止める | 自動テスト | **未検証** (実機での昇格 Explorer が無い) |

---

## 4. 計測方法（再現手順）

### 4.1 コマンド

```powershell
# 1. 現状の診断（フック DLL / ホスト / kill switch / メトリクスの鮮度）
rwm doctor

# 2. メニュー構築コスト（シェルクエリ）
rwm bench --runs 5 C:\apps\RustWindowsMenu

# 3. アイドル時の CPU・メモリ・先読み回数（ホスト起動中に実行）
rwm start
rwm bench --runs 5 --idle-seconds 10 C:\apps\RustWindowsMenu
rwm stop

# 4. 投機キャッシュの統計（右クリックを数回行った後のホストから取得）
rwm status --json
rwm bench --runs 5 C:\apps\RustWindowsMenu
```

`rwm bench` の出力末尾に `Speculative cache` と `Idle cost` が追加されます。

### 4.2 指標の定義

| 指標 | 定義 | 注意 |
|---|---|---|
| Cold / Warm root, query | シェルにメニューを問い合わせる時間。Cold は初回 (DLL 読み込み込み)、Warm は 2 回目以降の p50/p95 | `rwm bench` は使い捨てのプロセスで測定するため、Explorer 本体のウォーム状態とは完全には一致しない |
| IPC handoff | 共有メモリ経由でホストに表示を依頼する往復時間（合成測定 200 回） | メニュー構築そのものは含まない |
| **クリック → 表示** | hook が表示要求を書き込んだ時刻から、ホストが実際にポップアップを出す直前までの時間 | Explorer 内でのヒットテストと IPC 書き込みの時間は含まない |
| キャッシュヒット率 | `show_claimed / (show_claimed + show_missed)` | hook が claim せず Explorer 標準に落ちたケースはホストから見えないため、**ホストが判定した分のみ**の値 |
| アイドル CPU | 対象プロセスの CPU 時間の差分 / 経過時間 (コア数で正規化しない) | Explorer と並べて表示し、RWM の追加コストとして読む |
| 先読み回数 (idle) | アイドル計測区間内の `prefetch_requests` の増分 | 0 が期待値。メニューを開いていないのに増える場合は要調査 |

メトリクスの保存先は `%LOCALAPPDATA%\RustWindowsMenu\metrics.json` で、ホストが 5 秒間隔で間欠フラッシュします。
`BUILD_ID` か `METRICS_VERSION` が一致しないスナップショットは読み捨てるため、古いバイナリの数字が混ざることはありません。

---

## 5. この環境での計測値（v0.4.1, release ビルド）

| 計測 | 値 |
|---|---|
| Cold root (ファイル, 12 MSIX) | 462.829 ms (query 409.601 ms) |
| Warm root p50 / p95 | 47.277 / 49.111 ms |
| Warm query p50 / p95 | 46.489 / 47.853 ms |
| Eager submenu (右クリック時に先読みされるサブメニュー) | 17.594 ms |
| IPC handoff | 0.0001 ms |
| 投機キャッシュ | この計測では右クリック操作が無いため prefetch 0 / claim 0 / hit rate n/a |
| アイドル 10 秒: rwm-host | CPU 0.00 %, ワーキングセット 15.8 MB (増減 0 KB) |
| アイドル 10 秒: explorer | CPU 0.00 %, ワーキングセット 417.0 MB |
| アイドル 10 秒: 先読み回数 | 0 |
| フォルダ背景 (cold / warm p50 / p95) | 469.712 ms / 41.647 ms / 726.225 ms (3 回) |
| OneDrive フォルダ (cold query / warm query) | 1.240 ms / 0.128 ms |
| UNC `\\localhost\C$\apps` (cold / warm query) | 401.013 ms / 94.032 ms |

> 参考: デバッグビルド (`target\debug`) では warm p50 45.4 ms、ホストのワーキングセット 19.7 MB、Explorer のアイドル CPU 0.20 % でした。release の数値はこの表のとおりです。

---

## 6. 既知の制限

1. **ヒット率はホスト側の視点のみ。** hook が claim せず Explorer 標準メニューに落ちた場合、その回数は `metrics.json` に現れません。`rwm doctor` の Host / Cache metrics と併読してください。
2. **クリック → 表示の計測は「表示要求の書き込み後」から。** Explorer 内でのヒットテストや IPC 書き込みの時間は含まれません。`demo_capture` の画面収録値とは定義が異なります。
3. **メトリクスは 5 秒間隔。** ホスト停止直前の数値は最大 5 秒分失われます。`rwm stop` は停止前に最終フラッシュを行うため、`stop` 経由なら欠落しません。
4. **`bench` の `Perceived remaining latency` は保持時間が warm 実測より長いと 0.000 になる。** 定義上 `max(0, warm_p50 - hold_ms)` 相当のため、`hold >= warm_p50` では必ず 0 表示になります。
5. **フォルダ背景の p95 は項目数が少ないと最遅値に一致する。** 3 回計測では p95 が最大値と同じになります。安定した比較には `--runs` を増やしてください。
6. **`menu_cache::tests::sta_worker_menu_dismisses_on_cancel_and_foreground_loss` は既定で `#[ignore]`。** 実行には STA スレッドが前面ウィンドウを取得できる環境が必要で、非対話のバックグラウンド実行では `SetForegroundWindow` が拒否されて失敗し得ます (失敗時のメッセージ: `menu remained stuck after losing foreground focus`)。
7. **名前変更ではなく「同一パスで削除→再作成」の場合**、PIDL が同じになるため TTL (既定 8 秒) の範囲では古いメニューが使われ得ます。
8. **`rwm stop` はホストを停止するが、古いバージョンの残骸があると exit code 1 を返すことがある** (例: `orphan detach sweep: 0 acknowledgements / 78 messages`)。停止自体は完了しており、`Get-Process rwm-host` が空であることを確認してください。

---

## 7. 緊急停止と復旧

| 状況 | 操作 |
|---|---|
| すぐに標準メニューへ戻したい | `%LOCALAPPDATA%\RustWindowsMenu\DISABLE_HOOK` に空ファイルを作成 (最大 1 秒で反映)。削除すれば復帰 |
| ホストだけ止めたい | `rwm stop`。Explorer 側のフックは `rwm install` 済みなら `rwm uninstall` まで残るが、ホスト不在時は自動的に標準メニューへフォールバックする |
| 状態を確認したい | `rwm status --json`, `rwm doctor` |
| 二重表示・消え残りが起きた | `rwm stop` → `rwm start`。`CancelMenu.v3` の後始末が走る |
| 完全に元へ戻したい | `rwm uninstall` (登録解除・スタートアップ削除・PATH 削除)。`--purge` で設定とメトリクスも削除 |
| ログを見たい | `RWM_LOG=debug rwm start` (標準エラー出力)。ファイルログは持ちません |

`rwm doctor` の `Kill switch` / `Host` / `Cache metrics` 行が、上記のどの状態にあるかを示します。
`Cache metrics` が `stale` の場合はホストが停止または応答していないと判断できます。

---

## 8. 未検証項目の再現手順（実機での確認方法）

1. `rwm install --classic` → Explorer を再起動 → デスクトップとフォルダ上で右クリックし、標準項目が欠けないことを確認。
2. 単一 / 複数 / Shift 複数 / フォルダ背景 / デスクトップ背景 でメニュー項目を標準と比較。
3. 右クリックを 5 回行い `rwm status --json` の `cache_metrics.hit_rate` と `click_to_menu_p50_ms` を記録。
4. USB メモリを接続し、そのフォルダ上で右クリック → 標準メニューが出ること、`metrics.json` の prefetch が増えないことを確認。
5. OneDrive のオフライン (クラウドのみ) ファイルを右クリックし、標準動作のままであることを確認。
6. UNC 共有を用意し、`\\server\share` 上で右クリック → RWM の先読みが走らず標準メニューが出ることを確認。
7. Explorer をタスクマネージャから再起動し、数秒以内に右クリックが再び高速化されること (sweep 5 秒) を確認。
8. `rwm stop` したまま右クリックし、標準メニューが出ること・二重表示が無いことを確認。
