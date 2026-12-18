# Explorerの右クリックメニューを先読みするRust実装と導入判断

## はじめに

Windowsのエクスプローラーの右クリックメニューには、OS標準の項目だけでなく、インストールされたシェル拡張の項目も並びます。構築に時間がかかる環境では、クリックしてからメニューが現れるまでの待ち時間が気になることがあります。

この記事では、[RustWindowsMenu](https://github.com/yebisu0529-ship-it/RustWindowsMenu)がメニューを先読みして表示する仕組みを読みます。あわせて、フォークで追加した計測と、このPCへの常用導入を見送った理由を整理します。高速化の数値だけでなく、計測に含まれない範囲とExplorerに組み込むリスクも扱います。

RustWindowsMenuは私が最初から作ったものではなく、上流プロジェクトを[フォーク](https://github.com/tonbiattack/RustWindowsMenu)しています。私は[PR #2](https://github.com/tonbiattack/RustWindowsMenu/pull/2)でキャッシュ統計とアイドル時コストの計測を追加し、互換性と導入判断を記録しました。この記事が参照するフォークの実装はコミット[`3420f1406aac1c025c6c776ffa8b0c99695bc63e`](https://github.com/tonbiattack/RustWindowsMenu/tree/3420f1406aac1c025c6c776ffa8b0c99695bc63e)、バージョンv0.4.1です。

## Explorer側のフックと外部ホストを分ける

リポジトリはRust 2021のワークスペースで、シェル操作とIPCを扱う`rwm-core`、Explorer内で動く`rwm-hook`、CLIとホストを含む`rwm-cli`に分かれています。[Cargo.toml](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/Cargo.toml#L1-L22)ではWindows APIの呼び出しに`windows` crateを使っています。これらを選択した経緯は、今回確認した資料だけでは特定できません。

```mermaid
flowchart LR
  Explorer[Explorerのフォルダビュー] -->|選択・ホバー・右クリック| Hook[Explorer内のフックDLL]
  Hook -->|先読み要求| IPC[共有メモリと通知]
  IPC --> Host[別プロセスのホスト]
  Host --> STA[メニュー構築用STAスレッド]
  STA --> Cache[メニューのキャッシュ]
  Hook -->|表示要求| Host
  Hook -->|条件不一致・構築失敗| Native[Explorer標準メニュー]
```

[ホスト側](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/menu_cache.rs#L1-L2)はメニューを専用のSTAスレッドで構築します。ただし、すべての処理がExplorerの外で行われるわけではありません。フックはExplorerのプロセス内で動き、条件に応じて同プロセス内でメニューを構築する経路もあります。

## 先読みは対象とタイミングを限定する

[先読み要求](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-hook/src/subclass.rs#L269-L329)は、背景や選択0件、16件超、ローカルファイルシステム以外を対象にしません。選択情報をシリアライズでき、共有メモリに書き込めた場合にホストへ通知します。先読みできないことと、メニュー自体を表示できないことは別です。

ホスト側は受け取った選択情報を復元し、対象やリパースポイントなどを確認してからメニューを構築します。[実装](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/menu_cache.rs#L943-L1026)では、保留中の先読みから最新の未着手要求を取り出します。作成したメニューは、選択を表すハッシュとクリップボードのシーケンス番号を使ってキャッシュします。

キャッシュには[件数の上限と有効期間](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/menu_cache.rs#L79-L175)があります。クリップボードや選択が変わるとメニューの内容も変わり得るため、単にファイル名だけで再利用するのではありません。一方、[検証記録](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/docs/compatibility.md#L149-L158)には、同一パスの削除・再作成ではPIDLが同じになり、有効期間内に古い内容を使う可能性があると記載されています。キャッシュは常に最新という保証ではありません。

## 共有メモリは失敗を受け入れる

Explorer内のフックと外部ホストは、名前付き共有メモリで要求を受け渡します。[共有領域](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-core/src/ipc_cache.rs#L102-L149)には、ホストの状態、キャッシュ済み候補、先読み要求、表示要求の領域があります。先読みのデータは最大16 KiBです。

要求の書き込みでは、スロットのロックを取得できない場合に待ち続けず失敗を返します。書き込み中と完了後でシーケンス番号の奇数・偶数を切り替え、読み取り側も番号と長さを確認します。次は[先読み要求の書き込み](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-core/src/ipc_cache.rs#L595-L630)の一部です。

```rust
let (_guard, _) = SlotLockGuard::try_acquire(&slot.lock)?;
let prev = slot.seq.load(Ordering::Relaxed);
let odd = prev.wrapping_add(1) | 1;
slot.seq.store(odd, Ordering::Release);
// 要求データの書き込みは省略
slot.seq.store(odd.wrapping_add(1), Ordering::Release);
```

ロックはプロセスIDを保持し、所有プロセスの終了を確認できる場合に回復を試みます。共有メモリの読み書き全体を「完全にロックフリー」とみなすのは正確ではありません。[実装](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-core/src/ipc_cache.rs#L240-L295)は原子的なロック取得を使い、[読み取り側](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-core/src/ipc_cache.rs#L424-L427)にも回数を限った取得処理があります。

クリック時、ホストへの表示要求には`SendMessageTimeoutW`を使います。[処理](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-hook/src/subclass.rs#L1113-L1164)が要求を引き受けてもらえなければ、フック側で構築済みメニューの利用やローカル構築を試みます。さらに構築できないなどの条件では[Explorerに処理を返します](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-hook/src/subclass.rs#L1172-L1253)。ホストに渡せなければ必ず直ちに標準メニューになる、という単純な分岐ではありません。

## ヒット率の分母と計測区間を決める

フォークの計測では、ホストが見た先読み、構築成功、表示要求の結果と時間を記録します。キャッシュヒット率は次の式です。

```text
show_claimed / (show_claimed + show_missed)
```

これは[ホスト側が判定した範囲](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/metrics.rs#L1-L11)の割合です。フック側でホストに渡さず標準経路に戻ったケースは分母に入りません。

「クリックから表示まで」と呼ばれる時間の[開始点](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/menu_cache.rs#L508-L535)は、ホストが表示要求を読み取り、シーケンス番号を確認した後です。[終点](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/menu_cache.rs#L1158-L1167)はメニュー表示処理`track_only`を呼ぶ直前です。ホストが受け入れてそこに到達した要求だけが対象で、クリックから画面への描画完了までの時間ではありません。Explorer内のヒットテスト、IPC書き込み、ホスト受信までの時間は含みません。

[実測記録](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/docs/compatibility.md#L128-L143)では、[Windows 11 26H2 build 26300、releaseビルド、クラシックメニュー有効の環境](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/docs/compatibility.md#L13-L21)で、ファイルに対するシェル問い合わせのwarm rootがp50 47.277 ms、p95 49.111 msでした。これは使い捨てプロセスでの`rwm bench`の計測で、Explorer上の実際のクリックから表示までを測った値ではありません。今回のフォーク側計測ではフックを常用導入しておらず、実利用時のヒット率も未確認です。

このPCでの測定では`Slow handlers`の表示が0件で、既存のwarm時の待ち時間も短かったため、[常用導入を見送っています](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/docs/adoption-decision.md#L9-L28)。この判断はその時点・その環境のものです。遅い拡張がある別のPCに、そのまま当てはめるものではありません。

## 便利さとExplorerへの影響を比べる

投機キャッシュは待機を前倒しできますが、予測が外れれば構築したメニューを使わずに終わります。また、Explorer内のDLLに不具合があれば、個別アプリではなくシェル全体へ影響が及ぶ可能性があります。panic時の処理中断や停止スイッチは実装されていますが、実際のExplorer再起動からの自動復帰、複数選択、高DPIなどは[当時の検証では未確認](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/docs/adoption-decision.md#L98-L106)です。

別の選択肢として、導入せず標準メニューを使い続ける、または原因となる拡張を調べる方法があります。後者でも拡張を無効にすれば、その機能は使えなくなります。レジストリ変更やフックの導入前には、対象環境での待ち時間、影響範囲、復旧方法を確認する必要があります。

## テストで確認できる範囲

[共有メモリのテスト](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-core/src/ipc_cache.rs#L667-L853)はホストとクライアントのやり取りや不一致を扱い、[メトリクスのテスト](https://github.com/tonbiattack/RustWindowsMenu/blob/3420f1406aac1c025c6c776ffa8b0c99695bc63e/crates/rwm-cli/src/metrics.rs#L277-L351)は統計計算を確認します。記事作成時に両方のテスト群を実行し、それぞれ4件が成功しました。最初のメトリクステストは一時ディレクトリの作成がアクセス拒否で失敗したため、作業ツリー内の一時ディレクトリを指定して再実行しました。これらのテストが通っても、すべてのExplorer拡張や実機でのフック動作が保証されるわけではありません。

## まとめ

RustWindowsMenuは、メニュー構築の先読みと表示要求をExplorer内のフックと外部ホストに分けています。対象と有効期間を絞り、共有メモリやホストを使えない場合の代替経路を用意することで、先読みできないケースも扱っています。

導入を判断するには、高速化した値だけでなく、その値が測った区間、ヒット率の分母、対象環境で未検証の復旧処理を確認する必要があります。今回の環境では、得られる改善とExplorer全体への影響を比べ、常用導入を見送りました。
