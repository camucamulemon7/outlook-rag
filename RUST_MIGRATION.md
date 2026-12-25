# Rust Migration Guide & Architecture (`outlook-rag`)

`outlook-rag` の全面 Rust 移行版 (`crates/outlook-rag`) の設計・導入・安全な移行／ロールバック手順・検証状況をまとめたドキュメントです。既存の Python 版 (`src/outlook_rag`) は `feat/rust-rewrite` ブランチ上でそのまま維持されており、データ形式・MCP ツール・CLI・環境変数・DPAPI キーファイルのすべてで後方互換性を保っています。

---

## 1. 移行の目的と成果サマリー

実機 Windows 11 環境での Python `v0.9.4` vs Rust リリースバイナリ (`outlook-rag.exe`) 比較結果（詳細: [benchmarks/rust-vs-python-2026-12-25.md](benchmarks/rust-vs-python-2026-12-25.md)）：

- **MCP 起動の劇的な高速化:** stdio ハンドシェイク `1,119.8 ms → 37.8 ms` (**29.6×**)、初回コールド検索 `2,547.3 ms → 71.7 ms` (**35.5×**)。
- **検索・同期処理の高速化:** Warm `hybrid` 検索 P50 `49.9 ms → 16.6 ms` (**3.0×**)、CLI `status` `3,667 ms → 29.0 ms` (**126×**)、`rebuild-vectors` `2,838 ms → 138.3 ms` (**20.5×**)、Outlook Classic 実機 20 件同期 `4,887 ms → 909 ms` (**5.37×**)。
- **メモリ使用量の大幅削減:** MCP 常駐プロセスツリー RSS `288.8 MB → 117.5 MB` (**-59.3%**)、CLI `status` `127.2 MB → 1.9 MB` (**67× 削減**)、実機同期ピーク RSS `246.8 MB → 124.7 MB` (**-49.5%**)。
- **Python / `uv` 非依存の単一 Windows バイナリ配布:** `outlook-rag.exe` + `resources/system.dic` のみで動作（`PATH` から Python/`uv` を完全除去した状態で動作確認済み）。

---

## 2. アーキテクチャとクレート選定

単純な Python コードの直訳ではなく、Rust の型安全性・ゼロコスト抽象化・非同期ランタイム・OS 原生 API を活かした構造に再設計しています。

| 責務 | 採用クレート / 実装 | 選定理由と互換性配慮 |
| --- | --- | --- |
| **MCP サーバー** | `rmcp 3.17` (`transport-io`) | 公式 Rust MCP SDK。`standard` (6 ツール) / `full` (15 ツール) プロファイル、`ToolAnnotations`、`structured_content`、`MAIL_SEARCH_INSTRUCTIONS` を完全再現。 |
| **非同期ランタイム** | `tokio 1` (`multi_thread`, 8 MiB stack) | Windows MSVC のデフォルト 1 MiB スタック制限を `build.rs` (`/STACK:8388608`) + Tokio 8 MiB スレッドスタックで回避し、LanceDB/DataFusion/COM の安定動作を保証。 |
| **SQLite + FTS5** | `rusqlite 0.44` (`bundled`, `backup`) | 既存 `metadata.sqlite` の全 16 テーブル・トリガ・FTS5 (`email_lexical`, `thread_lexical`)・`outlook_date_schema=2` をそのまま読み書き。Online Backup API (`backup-index`) 同梱。 |
| **ベクトルストア** | `lancedb 0.42.1` (`lance 15`, `arrow 59`) | Python 版 `lancedb 0.39.0` 作成テーブルと双方向読み書き互換を実測検証済み。ネイティブ事前フィルタとレガシー ID シャードの両対応。 |
| **日本語形態素解析** | `sudachi` (`WorksApplications/sudachi.rs` `v0.7.0`) | Python 版 `sudachipy 0.7.0` と同一コア・同一 Mode A 分割・同一 SudachiDict-core V1 (`system.dic`) を `OnceLock` で遅延メモリマップ読み込み。 |
| **Windows COM / WMI / OS 保護** | `windows 0.101` | `GetActiveObject` → `CoCreateInstance`、`GetTable` (`GetArray(64)` 遅延ストリーミング)、`Items.Restrict` フォールバック、MAPI `PropertyAccessor`、DPAPI (`CryptProtectData`/`CryptUnprotectData`)、Job Object (`KILL_ON_JOB_CLOSE` + 1 GiB 制限)、WMI `Win32_Process.Create`、Named Pipe 認証付き環境変数転送。 |
| **HTTP Embedding クライアント** | `reqwest 0.13` (`native-tls` / Schannel) | Windows 証明書ストア統合、3 回リトライ + `Retry-After` + ジッター + 100ms キャンセル監視、base64 float32、MRL `dimensions` フォールバック、非ブロッキング `query_cache`。 |
| **添付ファイル抽出** | `lopdf 0.48`, `zip 9`, `quick-xml 0.43`, `encoding_rs 0.8` | 隔離ワーカー (`_attachment-worker`, 1 GiB Job Object + 最小環境変数) 内で純 Rust 抽出（TXT / UTF-16 / CP932 / PDF / DOCX / XLSX / PPTX、ZIP 展開・エントリ上限防御）。 |
| **CLI** | `clap 4.6` | 既存の全サブコマンド・フラグ（`sync`, `search`, `status`, `sources`, `get-mail`, `thread`, `progress`, `job`, `failures`, `optimize`, `maintain`, `doctor`, `rebuild-vectors`, `rebuild-threads`, `backup-index`, `restore-index`, `set-api-key`）および内部ワーカーサブコマンドを提供。 |
| **ハッシュ / JSON 互換** | `pyjson.rs` | Python `json.dumps(..., sort_keys=True)` の厳密な区切り文字 `(", ", ": ")` と `ensure_ascii=True` エスケープを再現し、`index_identity`、`query_cache`、`folder_identity`、`thread_documents` 指紋、`next_cursor` 署名が Python 版とバイト単位で一致。 |

### モジュール構成 (`crates/outlook-rag/src/`)

- **設定・パス・共通基盤:** `settings.rs`, `paths.rs`, `pyjson.rs`, `error.rs`, `readiness.rs`
- **テキスト・ストレージ・Embedding:** `text.rs`, `database.rs`, `storage.rs`, `embeddings.rs`, `mail_metadata.rs`, `indexing.rs`, `threads.rs`, `coverage.rs`
- **検索・機能:** `search.rs`, `attributes.rs`, `features.rs`, `maintenance.rs`
- **Outlook・同期・プロセス隔離:** `outlook.rs`, `sync.rs`, `sync_planning.rs`, `attachments.rs`, `process_guard.rs`, `diagnostics.rs`, `jobs.rs`, `job_supervisor.rs`
- **MCP・CLI:** `tool_runtime.rs`, `mcp_server.rs`, `cli.rs`, `main.rs`, `lib.rs`

---

## 3. スタンドアロン Windows バイナリの導入（Python / `uv` 不要）

### 配布パッケージの配置

GitHub Releases の `outlook-rag-windows-x86_64.zip`（またはソースビルド成果物）を任意のディレクトリ（例: `C:\Tools\outlook-rag\`）へ展開します。

```text
C:\Tools\outlook-rag\
├── outlook-rag.exe
└── resources\
    └── system.dic    # SudachiDict-core (V1) 辞書ファイル
```

`system.dic` の探索優先順位：
1. 環境変数 `OUTLOOK_RAG_SUDACHI_DICT`（明示指定）
2. 実行ファイル横の `resources\system.dic` / `system.dic`
3. `%LOCALAPPDATA%\outlook-rag\resources\system.dic`
4. 既存 Python 環境（`.venv` 等）の `sudachidict_core\resources\system.dic`（移行期の自動フォールバック）

### OpenCode MCP 設定例（Python / `uvx` 不要）

```json
{
  "mcp": {
    "servers": {
      "outlook_rag": {
        "type": "local",
        "command": ["C:\\Tools\\outlook-rag\\outlook-rag.exe"],
        "environment": {
          "OUTLOOK_RAG_MODEL": "Qwen/Qwen3-Embedding-8B",
          "OUTLOOK_RAG_API_KEY": "YOUR_API_KEY"
        }
      }
    }
  }
}
```

> **互換性メモ:** 既存の `OUTLOOK_RAG_*` 環境変数、`config.json`、`%LOCALAPPDATA%\outlook-rag\locations\` の配置記録、および Python 版 `set-api-key` で作成した DPAPI 暗号化キーファイル (`*.dpapi`) は、そのまま変更なしで読み込まれます。

---

## 4. 安全な移行・ロールバック手順（再取得・再 Embedding 不要）

既存の SQLite (`metadata.sqlite`)・LanceDB (`vectors/`)・`embedding_cache`・`query_cache`・`thread_documents` はそのまま再利用されます。万一の破損防止のため、以下の手順を推奨します。

### 移行手順

1. **実行中の MCP サーバーとバックグラウンド同期ジョブを停止する**
   - OpenCode を閉じるか、`outlook-rag job status` で実行中ジョブが無いことを確認します。
2. **現行インデックスのペアバックアップを取得する（ロールバック用）**
   ```powershell
   # Python 版または Rust 版のどちらでも実行可能
   C:\Tools\outlook-rag\outlook-rag.exe backup-index C:\backups\outlook-rag-pre-rust
   ```
   - `backup-index` は reader/writer ロック下で `metadata.sqlite`（SQLite Online Backup API）と現在の `vectors/` 世代をペアで退避します。
3. **Rust 版で既存インデックスの健全性を検証する（読み取り専用・API 不要）**
   ```powershell
   C:\Tools\outlook-rag\outlook-rag.exe doctor
   C:\Tools\outlook-rag\outlook-rag.exe status
   ```
   - `"healthy": true` および既存のメール数・チャンク数・`thread_index` 状態が一致することを確認します。
4. **OpenCode の MCP 設定を `outlook-rag.exe` へ切り替えて再起動する**
   - 再同期や再 Embedding は不要です。`search_emails` でキャッシュ済みクエリや日本語検索をそのまま利用できます。

### ロールバック手順

Python 版へ戻す必要がある場合：

1. OpenCode を停止し、MCP 設定を元の `uvx ... outlook-rag` に戻します。
2. 通常の双方向運用であれば DB はそのまま Python 版で読み書き可能です。万一移行前のスナップショットへ完全に復元したい場合は、新しい出力先ディレクトリへリストアします（既存 DB を直接上書きしません）：
   ```powershell
   C:\Tools\outlook-rag\outlook-rag.exe restore-index C:\backups\outlook-rag-pre-rust C:\indexes\outlook-rag-restored
   ```
3. `OUTLOOK_RAG_DATA_DIR`（または設定ファイルの `data_dir`）を復元先ディレクトリに向けて `doctor` を確認します。

---

## 5. ソースからのビルド方法

```powershell
# 前提: Rust 1.85+ (edition 2024), protoc, Windows SDK (MSVC)
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace --locked
```

CI / リリース自動化：
- [`.github/workflows/ci.yml`](.github/workflows/ci.yml): 既存の Python テスト・Ruff・Mypy に加え、`ubuntu-24.04` / `windows-2025` で `cargo test --workspace --locked`、`cargo clippy -- -D warnings`、`cargo build --release --locked`、Python↔Rust 互換回帰テスト、Windows スタンドアロンバイナリ動作検証を実行。
- [`.github/workflows/release.yml`](.github/workflows/release.yml): リリースタグ時に `outlook-rag-windows-x86_64.zip`（`outlook-rag.exe` + `resources/system.dic` + `LICENSE` + `README.md`）と `.sha256` チェックサムを自動生成して GitHub Release に添付。

---

## 6. 検証済み項目と未検証項目（明記）

### 検証済み項目 (Windows 11 実機 + Outlook Classic)

- **Rust 単体・結合テスト:** `cargo test --workspace` **18/18 合格**（設定検証・`index_identity` 一致・Windows DPAPI 往復・Embedding リトライ/base64/MRL・Sudachi Mode A/チャンク v1-v3・全 7 検索モード/フィルタ/ページング/スレッド・同期/reconcile/リネーム/失敗リトライ/plan/maintain・添付ファイル抽出 TXT/CP932/UTF-16/DOCX/XLSX/PPTX・ZIP 制限・オフライン次元復元・`GetArray` 行/列優先正規化）。
- **静的解析・既存 Python 回帰:** `cargo clippy --workspace --all-targets -- -Dwarnings` 警告 0、Python 既存テスト **264/264 合格**、`ruff check` 合格、`mypy src` 合格、`scripts/check_release.py` 合格。
- **Python ↔ Rust 双方向 DB 互換 (`tests/verify_rust_python_compat.py`):**
  - Python 作成の SQLite + LanceDB + `embedding_cache` + `query_cache` + `thread_documents` + `mail_metadata` を Rust `doctor` が健全判定し、全 7 検索モードで同一結果・クエリキャッシュ 100% ヒットを確認。
  - Rust の `backup-index` / `restore-index` / `rebuild-vectors` / `maintain` 出力を Python `storage.doctor` および `app.search` が正常に読み取れることを確認。
  - Python `win32crypt` 暗号化 DPAPI キーファイルを Rust が復号し `Authorization: Bearer ...` 送信できることを確認。
  - 実 MCP `ClientSession` 経由で Rust MCP stdio のコールド起動・未初期化 DB 応答・`standard` (6 ツール) / `full` (15 ツール) プロファイル切替・`ping` を確認。
- **Windows 実機 Outlook Classic・障害復旧 (`tests/verify_rust_windows_outlook.py`):**
  - 実機 Outlook Classic COM 接続（3 ストア / PST 1 件含む / 43 フォルダ / エラー 0）。
  - 実機メールの `GetTable` (`GetArray(64)`) ストリーミング差分同期（3 件およびベンチマーク 20 件）と、Rust/Python 両 `doctor` での健全性確認。
  - MCP `sync_index(action="plan")` の実機 Outlook メタデータ件数プレビュー（4 期間オプション生成、本文読み取りなし、Embedding API 呼び出しなし）。
  - 実 WMI `Win32_Process.Create` + Named Pipe 環境変数転送によるデタッチドジョブ起動とキャンセル遷移。
  - MCP サーバー強制終了 (`TerminateProcess`) 時の Windows Job Object (`KILL_ON_JOB_CLOSE`) による `_tool-worker` 即時回収。
  - `_job-supervisor` ウォッチドッグの停止・状態遷移回収。
- **Python / `uv` 非依存スタンドアロン実行:** `PATH` を `%SystemRoot%\System32;%SystemRoot%` のみに制限した隔離ディレクトリで `outlook-rag.exe` + `resources\system.dic` の単独動作を確認。
- **Python vs Rust ベンチマーク:** 起動時間・検索速度・同期／再構築速度・メモリ使用量の実測比較を完了（[benchmarks/rust-vs-python-2026-12-25.md](benchmarks/rust-vs-python-2026-12-25.md)）。

### 未検証項目（制約により本機で未実施のもの）

1. **GitHub Actions リモートランナー上での実行確認:** `.github/workflows/ci.yml` および `release.yml` のワークフロー定義は整備・構文確認済みですが、実際の GitHub ホストランナー (`ubuntu-24.04` / `windows-2025`) への push・CI 実行・Release ZIP 公開は未実行です（ローカルブランチ `feat/rust-rewrite` 上の作業のため）。
2. **Linux 環境での Rust ビルド・テスト実行:** Windows 11 ホストで検証したため、`#[cfg(not(windows))]` パスの Linux 実機コンパイル・テストは GitHub Actions `ubuntu-24.04` ジョブでの確認が必要です。
3. **実外部 Embedding サーバー (vLLM / OpenWebUI / Qwen3-Embedding-8B 等) に対する大規模検索精度評価 (`evaluate_search.py` / `verify_live_search.py`):** 本検証ではローカル HTTP モックと合成ベクトルで検索ランキング・RRF・閾値・キャッシュの同一性を確認しましたが、外部本番 API + 実プライベートラベルセットでの Recall@10/MRR 評価は未実施です。
4. **100 万通スケール (`benchmark_mail_search.py`, 50 GiB+ 一時領域要) での ANN 構築・検索負荷試験:** 200 通共有コーパスおよび実機 20 通同期で比較済みですが、100 万通規模の長期メモリ挙動・IVF-HNSW-Flat 構築時間は未計測です。
5. **非日本語 / 非米国ロケール（例: 欧州 `DD.MM.YYYY` 等）の Windows 地域設定での Outlook Jet 日付フィルタ実機検証:** `GetDateFormatEx`/`GetTimeFormatEx` は Python 版と同じ Win32 API を使用していますが、実機検証は本機ロケールのみで実施しています。
6. **実 Outlook 環境での PST 実行中切断（ドライブ抜去）・COM ハング時の 10 秒ウォッチドッグ強制終了・PDF/暗号化 PDF 添付ファイル実機抽出:** 結合テストおよびウォッチドッグキャンセル遷移は検証済みですが、実 Outlook プロセスを強制ハングさせた状態での 10 秒タイムアウト強制終了や、複雑な実務 PDF/Office 添付ファイル群の網羅検証は未実施です。
