# Python vs. Rust Benchmark Report (2026-12-25)

Measured head-to-head on Windows 11 (`x86_64`) comparing the existing Python `v0.9.4` implementation (`.venv` Python 3.13, `lancedb 0.39.0`, `sudachipy 0.7.0`, `mcp 1.30.0`, `pywin32 312`) against the standalone Rust release binary (`target/release/outlook-rag.exe`, `204.44 MB`, compiled with `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `lancedb 0.42.1`, `sudachi.rs v0.7.0`, `rmcp 3.17`, `windows 0.101`).

Raw JSON measurements: [`benchmarks/rust-vs-python-2026-12-25.json`](rust-vs-python-2026-12-25.json)
Benchmark harness: [`tests/benchmark_python_vs_rust.py`](../tests/benchmark_python_vs_rust.py)

## 1. Summary Table

### Startup, Search, and Memory (200-email shared Japanese/English corpus, 128D vectors)

| Workload | Metric | Python (`v0.9.4`) | Rust (`outlook-rag.exe`) | Improvement |
| --- | --- | ---: | ---: | ---: |
| **MCP stdio cold handshake** | Startup latency | `1,119.8 ms` | **`37.8 ms`** | **29.6× faster** |
| **MCP first cold search (`lexical`)** | First-call latency | `2,547.3 ms` | **`71.7 ms`** | **35.5× faster** |
| **MCP warm `hybrid` search** (cached query, 30 runs) | P50 / P95 | `49.9 ms` / `68.3 ms` | **`16.6 ms` / `19.6 ms`** | **3.0× / 3.5× faster** |
| **MCP warm `lexical` search** (30 runs) | P50 / P95 | `17.1 ms` / `21.7 ms` | **`9.3 ms` / `11.2 ms`** | **1.85× / 1.95× faster** |
| **MCP warm `metadata` search** (30 runs) | P50 / P95 | `7.4 ms` / `8.8 ms` | **`4.9 ms` / `5.8 ms`** | **1.52× / 1.53× faster** |
| **MCP warm process-tree RSS** (server + helper) | Memory | `288.8 MB` | **`117.5 MB`** | **-59.3% (2.46× less)** |
| **CLI `status`** (cold, 5 runs) | P50 / Peak RSS | `3,666.9 ms` / `127.2 MB` | **`29.0 ms` / `1.9 MB`** | **126× faster / 67× less RAM** |
| **CLI `search --mode metadata`** (cold, 5 runs) | P50 / Peak RSS | `3,134.0 ms` / `121.2 MB` | **`25.6 ms` / `2.1 MB`** | **122× faster / 58× less RAM** |
| **CLI `search --mode lexical`** (cold, 5 runs) | P50 / Peak RSS | `3,479.8 ms` / `202.5 MB` | **`83.9 ms` / `44.1 MB`** | **41.5× faster / 4.6× less RAM** |

### Offline Rebuild & Live Outlook Classic Sync

| Workload | Metric | Python (`v0.9.4`) | Rust (`outlook-rag.exe`) | Improvement |
| --- | --- | ---: | ---: | ---: |
| **CLI `rebuild-vectors`** (200 emails, 3 runs) | P50 / Peak RSS | `2,838.0 ms` / `145.0 MB` | **`138.3 ms` / `27.9 MB`** | **20.5× faster / 5.2× less RAM** |
| **CLI `rebuild-threads`** (200 emails, 3 runs) | P50 / Peak RSS | `3,656.7 ms` / `200.5 MB` | **`201.9 ms` / `90.1 MB`** | **18.1× faster / 2.2× less RAM** |
| **Live Outlook Classic sync** (20 real emails, `GetTable` COM + local synth HTTP embed) | Wall time / Peak RSS | `4,886.8 ms` / `246.8 MB` | **`909.4 ms` / `124.7 MB`** | **5.37× faster / -49.5% RAM** |

## 2. Methodology & Caveats

1. **Shared Database Compatibility:** The 200-email corpus (`metadata.sqlite`, LanceDB `vectors/`, `embedding_cache`, `query_cache`, `thread_documents`, `mail_metadata`) was created once by Python and read directly by both Python and Rust without re-embedding.
2. **Process-Tree RSS:** Both CLI and MCP benchmarks sample the full process tree (parent + helper child processes) via `psutil` in a background sampler thread while draining `stdout`/`stderr` to avoid pipe deadlocks.
3. **Live Outlook Classic Sync:** Both Python and Rust synced the exact same 20 real Outlook Classic emails from the same populated folder using `GetTable` (`GetArray(64)`) into isolated temporary directories against an identical local `127.0.0.1` synthetic 128D embedding HTTP server. No email contents were logged or sent externally.
4. **Scope Limits:** These measurements isolate local engine startup, SQLite/FTS5/LanceDB/Sudachi/COM overhead, and memory footprint; in production, uncached semantic searches and initial bulk indexing remain additionally bounded by the external embedding API's network/inference latency.

## 3. Reproduction

```powershell
# Build release Rust binary first
cargo build --release --workspace

# Run head-to-head benchmark
$env:PYTHONUTF8 = "1"
.venv\Scripts\python.exe tests/benchmark_python_vs_rust.py
```
