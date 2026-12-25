"""Head-to-head benchmark: Python vs Rust outlook-rag.

Measures on an identical synthetic Japanese/English corpus:
- MCP stdio cold-start handshake latency & peak RSS memory
- Warm MCP search_emails latency (P50 / P95 across 30 calls) & helper RSS memory
- CLI cold startup latency (`status`, `search --mode lexical`, `search --mode metadata`)
- Indexing / sync throughput (100 synthetic mails against a local mock embedding HTTP server)
"""

from __future__ import annotations

import asyncio
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import threading
import time

import anyio
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
import psutil

from outlook_rag import app


ROOT = Path(__file__).resolve().parents[1]


def rust_binary() -> Path:
    for rel in ("target/release/outlook-rag.exe", "target/debug/outlook-rag.exe", "target/release/outlook-rag"):
        p = ROOT / rel
        if p.is_file():
            return p
    raise FileNotFoundError("Rust binary not found")


def percentile(values: list[float], pct: float) -> float:
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int(round((pct / 100.0) * (len(ordered) - 1)))))
    return round(ordered[idx], 2)


def run_and_sample_rss(cmd: list[str], env: dict[str, str], interval: float = 0.005) -> tuple[float, float, bytes]:
    """Run a subprocess without pipe deadlocks while sampling peak process-tree RSS in a helper thread."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    stop_event = threading.Event()
    peak_rss = [0]

    def sampler():
        try:
            p = psutil.Process(proc.pid)
        except (psutil.NoSuchProcess, psutil.AccessDenied):
            return
        while not stop_event.is_set():
            try:
                rss = p.memory_info().rss
                for ch in p.children(recursive=True):
                    rss += ch.memory_info().rss
                if rss > peak_rss[0]:
                    peak_rss[0] = rss
            except (psutil.NoSuchProcess, psutil.AccessDenied):
                break
            stop_event.wait(interval)

    th = threading.Thread(target=sampler, daemon=True)
    th.start()
    out, err = proc.communicate()
    stop_event.set()
    th.join(timeout=1.0)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(f"CLI failed: {cmd}\n{err.decode('utf-8', 'replace')}")
    return elapsed_ms, peak_rss[0] / (1024 * 1024), out


def measure_cli_cold(cmd: list[str], env: dict[str, str], runs: int = 5) -> dict:
    times_ms = []
    peak_rss_mb = 0.0
    for _ in range(runs):
        elapsed, rss_mb, _ = run_and_sample_rss(cmd, env, interval=0.005)
        times_ms.append(elapsed)
        peak_rss_mb = max(peak_rss_mb, rss_mb)
    return {
        "p50_ms": round(statistics.median(times_ms), 2),
        "p95_ms": percentile(times_ms, 95),
        "min_ms": round(min(times_ms), 2),
        "peak_rss_mb": round(peak_rss_mb, 1),
    }


async def measure_mcp_server(command: str, args: list[str], env: dict[str, str], warm_runs: int = 30) -> dict:
    params = StdioServerParameters(command=command, args=args, env=env)
    t0 = time.perf_counter()
    async with stdio_client(params) as (read, write):
        async with ClientSession(read, write) as session:
            await session.initialize()
            handshake_ms = (time.perf_counter() - t0) * 1000.0

            t1 = time.perf_counter()
            first = await session.call_tool("search_emails", {"query": "PCIe 承認", "mode": "lexical"})
            first_search_ms = (time.perf_counter() - t1) * 1000.0
            assert not first.isError, first

            warm_lexical = []
            for _ in range(warm_runs):
                ts = time.perf_counter()
                res = await session.call_tool("search_emails", {"query": "PCIe 承認", "mode": "lexical"})
                warm_lexical.append((time.perf_counter() - ts) * 1000.0)
                assert not res.isError

            warm_hybrid = []
            for _ in range(warm_runs):
                ts = time.perf_counter()
                res = await session.call_tool("search_emails", {"query": "PCIe 承認", "mode": "hybrid"})
                warm_hybrid.append((time.perf_counter() - ts) * 1000.0)
                assert not res.isError

            warm_metadata = []
            for _ in range(warm_runs):
                ts = time.perf_counter()
                res = await session.call_tool("search_emails", {"query": "", "mode": "metadata", "sender": "tanaka@"})
                warm_metadata.append((time.perf_counter() - ts) * 1000.0)
                assert not res.isError

            # Sample RSS of this child MCP server tree while warm
            me = psutil.Process(os.getpid())
            rss_bytes = 0
            for child in me.children(recursive=True):
                try:
                    rss_bytes += child.memory_info().rss
                except (psutil.NoSuchProcess, psutil.AccessDenied):
                    pass

            return {
                "handshake_ms": round(handshake_ms, 2),
                "first_search_ms": round(first_search_ms, 2),
                "warm_lexical_p50_ms": round(statistics.median(warm_lexical), 2),
                "warm_lexical_p95_ms": percentile(warm_lexical, 95),
                "warm_hybrid_cached_p50_ms": round(statistics.median(warm_hybrid), 2),
                "warm_hybrid_cached_p95_ms": percentile(warm_hybrid, 95),
                "warm_metadata_p50_ms": round(statistics.median(warm_metadata), 2),
                "warm_metadata_p95_ms": percentile(warm_metadata, 95),
                "warm_tree_rss_mb": round(rss_bytes / (1024 * 1024), 1),
            }


def main():
    rs_bin = rust_binary()
    py_exe = sys.executable

    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        root = Path(tmp)
        idx_dir = root / "index"
        cfg = {
            "model": "benchmark-model",
            "dimensions": 128,
            "embedding_url": "http://127.0.0.1:1/embeddings",
            "data_dir": str(idx_dir),
            "text_cleaning_version": 2,
            "embedding_batch_size": 16,
            "embedding_concurrent_requests": 2,
            "sync_batch_emails": 16,
        }
        cfg_file = root / "config.json"
        cfg_file.write_text(json.dumps(cfg), encoding="utf-8")

        # Build a 200-mail shared corpus using Python (with 128D deterministic vectors)
        def synth_embed(texts, _cfg, *, query=False, client=None):
            out = []
            for t in texts:
                h = hashlib.sha256(t.encode()).digest()
                vec = [(b - 128.0) / 128.0 for b in (h * 4)[:128]]
                norm = sum(x * x for x in vec) ** 0.5 or 1.0
                out.append([x / norm for x in vec])
            return out

        from unittest.mock import patch
        t_py_idx = time.perf_counter()
        with (
            patch.object(app, "config", return_value=cfg),
            patch.object(app, "local_config", return_value=cfg),
            patch.object(app, "embed", side_effect=synth_embed),
        ):
            sql, table = app.open_store(cfg)
            try:
                mails = []
                for i in range(200):
                    mails.append({
                        "id": hashlib.sha256(f"bench-{i}".encode()).hexdigest(),
                        "entry_id": f"bench-{i}",
                        "store_id": "pst-store",
                        "folder": "Archive/2026" if i % 2 == 0 else "Primary/Inbox",
                        "subject": f"PCIe Gen7 承認検討 #{i} HT-{5000 + i}",
                        "sender": "Tanaka@example.invalid" if i % 3 == 0 else "Suzuki@example.invalid",
                        "recipients": "team@example.invalid",
                        "received": f"2026-10-{(i % 28) + 1:02d}T10:00:00+09:00",
                        "modified": f"2026-10-{(i % 28) + 1:02d}T10:00:00+09:00",
                        "body": f"第{i}回のPCIe仕様レビュー結果と東京出張の承認報告です。性能試験および予算確認を完了しました。",
                        "conversation_id": f"conv-{i // 4}",
                        "sender_name": "田中 太郎" if i % 3 == 0 else "鈴木 花子",
                        "cc": "manager@example.invalid",
                        "internet_message_id": f"<bench-{i}@example.invalid>",
                        "has_attachments": i % 5 == 0,
                        "categories": "",
                        "importance": 1,
                    })
                app.upsert_mails(mails, sql, table, cfg)
                app.cached_query_vector("PCIe 承認", sql, cfg)
            finally:
                sql.close()
        py_index_ms = round((time.perf_counter() - t_py_idx) * 1000.0, 2)

        env = {k: v for k, v in os.environ.items() if not k.startswith("OUTLOOK_RAG_")}
        env["PYTHONUTF8"] = "1"

        # 1. CLI cold startup benchmarks
        py_cli_status = measure_cli_cold([py_exe, "-m", "outlook_rag.entry", "--config", str(cfg_file), "status"], env)
        rs_cli_status = measure_cli_cold([str(rs_bin), "--config", str(cfg_file), "status"], env)

        py_cli_lex = measure_cli_cold([py_exe, "-m", "outlook_rag.entry", "--config", str(cfg_file), "search", "--mode", "lexical", "PCIe 承認"], env)
        rs_cli_lex = measure_cli_cold([str(rs_bin), "--config", str(cfg_file), "search", "--mode", "lexical", "PCIe 承認"], env)

        py_cli_meta = measure_cli_cold([py_exe, "-m", "outlook_rag.entry", "--config", str(cfg_file), "search", "--mode", "metadata", "--sender", "tanaka@"], env)
        rs_cli_meta = measure_cli_cold([str(rs_bin), "--config", str(cfg_file), "search", "--mode", "metadata", "--sender", "tanaka@"], env)

        # 2. Rebuild-vectors & rebuild-threads offline throughput (200 mails, 128D)
        py_rebuild = measure_cli_cold([py_exe, "-m", "outlook_rag.entry", "--config", str(cfg_file), "rebuild-vectors"], env, runs=3)
        rs_rebuild = measure_cli_cold([str(rs_bin), "--config", str(cfg_file), "rebuild-vectors"], env, runs=3)

        py_threads = measure_cli_cold([py_exe, "-m", "outlook_rag.entry", "--config", str(cfg_file), "rebuild-threads"], env, runs=3)
        rs_threads = measure_cli_cold([str(rs_bin), "--config", str(cfg_file), "rebuild-threads"], env, runs=3)

        # 3. MCP stdio handshake + warm search + memory
        py_mcp = asyncio.run(measure_mcp_server(py_exe, ["-m", "outlook_rag.entry", "--config", str(cfg_file)], env))
        rs_mcp = asyncio.run(measure_mcp_server(str(rs_bin), ["--config", str(cfg_file)], env))

        # 4. Real Outlook Classic bounded sync throughput (20 real emails, local synthetic embedding HTTP server)
        sync_bench: dict = {"available": False}
        probe_src = subprocess.run(
            [str(rs_bin), "--config", str(cfg_file), "sources"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            env=env,
            timeout=30,
        )
        if probe_src.returncode == 0:
            src_data = json.loads(probe_src.stdout)
            target_folder = None
            for store in src_data.get("stores", []):
                for f in store.get("folders", []):
                    if f.get("included") and (f.get("item_count") or 0) >= 20:
                        target_folder = f["path"]
                        break
                if target_folder:
                    break
            if target_folder:
                class SynthEmbedHandler(BaseHTTPRequestHandler):
                    def do_POST(self):
                        length = int(self.headers.get("Content-Length", "0"))
                        body = json.loads(self.rfile.read(length))
                        inputs = body.get("input", [])
                        data = []
                        for idx, txt in enumerate(inputs):
                            h = hashlib.sha256(txt.encode("utf-8", "replace")).digest()
                            vec = [(b - 128.0) / 128.0 for b in (h * 4)[:128]]
                            norm = sum(x * x for x in vec) ** 0.5 or 1.0
                            data.append({"index": idx, "embedding": [x / norm for x in vec]})
                        payload = json.dumps({"data": data}).encode("utf-8")
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(payload)))
                        self.end_headers()
                        self.wfile.write(payload)

                    def log_message(self, *args):
                        pass

                srv = ThreadingHTTPServer(("127.0.0.1", 0), SynthEmbedHandler)
                srv_port = srv.server_address[1]
                srv_thread = threading.Thread(target=srv.serve_forever, daemon=True)
                srv_thread.start()
                try:
                    sync_env = dict(env, OUTLOOK_RAG_API_KEY="bench-local-key")

                    def run_sync_trial(cmd_prefix: list[str], tag: str) -> dict:
                        trial_dir = root / f"sync-{tag}"
                        trial_cfg = {
                            "model": "sync-bench",
                            "dimensions": 128,
                            "embedding_url": f"http://127.0.0.1:{srv_port}/embeddings",
                            "data_dir": str(trial_dir),
                            "folders": [target_folder],
                            "sync_max_emails": 20,
                            "sync_max_total_emails": 20,
                            "sync_max_scanned": 50,
                            "sync_max_seconds": 60,
                        }
                        trial_cfg_path = root / f"sync-{tag}.json"
                        trial_cfg_path.write_text(json.dumps(trial_cfg), encoding="utf-8")
                        full_cmd = cmd_prefix + [
                            "--config",
                            str(trial_cfg_path),
                            "sync",
                            "--folders",
                            target_folder,
                            "--max-total-emails",
                            "20",
                            "--max-scanned",
                            "50",
                            "--max-seconds",
                            "60",
                        ]
                        elapsed_ms, rss_mb, out = run_and_sample_rss(full_cmd, sync_env, interval=0.01)
                        parsed = json.loads(out.decode("utf-8"))
                        return {
                            "elapsed_ms": round(elapsed_ms, 2),
                            "indexed_total": parsed.get("indexed_total", 0),
                            "scanned_total": parsed.get("scanned_total", 0),
                            "peak_rss_mb": round(rss_mb, 1),
                        }

                    py_sync = run_sync_trial([py_exe, "-m", "outlook_rag.entry"], "py")
                    rs_sync = run_sync_trial([str(rs_bin)], "rs")
                    sync_bench = {"available": True, "python": py_sync, "rust": rs_sync}
                finally:
                    srv.shutdown()
                    srv.server_close()

        report = {
            "binary": str(rs_bin),
            "binary_size_mb": round(rs_bin.stat().st_size / (1024 * 1024), 2),
            "corpus": {"emails": 200, "dimensions": 128, "python_initial_index_ms": py_index_ms},
            "cli_status": {"python": py_cli_status, "rust": rs_cli_status},
            "cli_search_lexical": {"python": py_cli_lex, "rust": rs_cli_lex},
            "cli_search_metadata": {"python": py_cli_meta, "rust": rs_cli_meta},
            "cli_rebuild_vectors": {"python": py_rebuild, "rust": rs_rebuild},
            "cli_rebuild_threads": {"python": py_threads, "rust": rs_threads},
            "mcp_stdio": {"python": py_mcp, "rust": rs_mcp},
            "live_outlook_sync_20": sync_bench,
        }
        print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
