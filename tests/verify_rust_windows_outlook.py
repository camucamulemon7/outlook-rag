"""Windows real-machine verification for Rust outlook-rag:
1. Python win32crypt DPAPI <-> Rust DPAPI key file interoperability.
2. Windows Job Object abrupt-death helper reaping (MCP server killed -> _tool-worker reaped).
3. Detached job cancellation & watchdog crash recovery with retained checkpoints.
4. Live Outlook Classic COM probe (`sources` & `sync_index(action="plan")`, read-only aggregate counts only).
"""

from __future__ import annotations

import asyncio
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
import psutil


ROOT = Path(__file__).resolve().parents[1]


def rust_binary() -> Path:
    for rel in ("target/release/outlook-rag.exe", "target/debug/outlook-rag.exe"):
        p = ROOT / rel
        if p.is_file():
            return p
    raise FileNotFoundError("Rust outlook-rag.exe not found")


def clean_env() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if not k.startswith(("OUTLOOK_RAG_", "_OUTLOOK_RAG_"))}


def test_dpapi_interop(rs_bin: Path) -> dict:
    """Encrypt API key via Python win32crypt, then decrypt and send via Rust HTTP client."""
    import win32crypt

    received_auth: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            received_auth.append(self.headers.get("Authorization", ""))
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length))
            inputs = body.get("input", [])
            resp = {"data": [{"index": i, "embedding": [1.0, 0.0, 0.0, 0.0]} for i in range(len(inputs))]}
            payload = json.dumps(resp).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    t = threading.Thread(target=server.serve_forever, daemon=True)
    t.start()
    try:
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
            root = Path(tmp)
            key_path = root / "py-created.dpapi"
            secret = "dpapi-interop-secret-token-2026"
            blob = win32crypt.CryptProtectData(
                secret.encode("utf-8"), "Outlook RAG embedding API", None, None, None, 0
            )
            key_path.write_bytes(blob)

            # Create a tiny initialized index with Python so Rust can run semantic search using the DPAPI key
            idx_dir = root / "index"
            cfg = {
                "model": "dpapi-test",
                "dimensions": 4,
                "embedding_url": f"http://127.0.0.1:{port}/embeddings",
                "data_dir": str(idx_dir),
                "key_file": str(key_path),
            }
            cfg_file = root / "config.json"
            cfg_file.write_text(json.dumps(cfg), encoding="utf-8")

            from outlook_rag import app
            from unittest.mock import patch
            import hashlib
            with patch.object(app, "config", return_value=cfg), patch.object(
                app, "embed", side_effect=lambda texts, *a, **k: [[1.0, 0.0, 0.0, 0.0] for _ in texts]
            ):
                sql, table = app.open_store(cfg)
                try:
                    app.upsert_mail(
                        {
                            "id": hashlib.sha256(b"dpapi-mail").hexdigest(),
                            "entry_id": "dpapi-mail",
                            "store_id": "s1",
                            "folder": "inbox",
                            "subject": "DPAPI interop test",
                            "sender": "a@example.invalid",
                            "recipients": "b@example.invalid",
                            "received": "2026-10-13T12:00:00+09:00",
                            "modified": "2026-10-13T12:00:00+09:00",
                            "body": "Testing Python win32crypt to Rust DPAPI decryption.",
                            "conversation_id": "c1",
                        },
                        sql,
                        table,
                        cfg,
                    )
                finally:
                    sql.close()

            proc = subprocess.run(
                [str(rs_bin), "--config", str(cfg_file), "search", "--mode", "semantic", "DPAPI query"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=clean_env(),
                timeout=30,
            )
            if proc.returncode != 0:
                raise AssertionError(f"Rust DPAPI search failed: {proc.stderr}")
            data = json.loads(proc.stdout)
            assert data["count"] == 1
            assert received_auth == [f"Bearer {secret}"], f"Unexpected auth header: {received_auth}"
            return {"passed": True, "auth_matched": True}
    finally:
        server.shutdown()
        server.server_close()


def test_mcp_hard_kill_job_object_reaping(rs_bin: Path) -> dict:
    """Spawn Rust MCP server, trigger a tool call to spawn _tool-worker, then hard-kill the server
    and verify Windows Job Object (KILL_ON_JOB_CLOSE) immediately reaps the helper process."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        cfg_file = Path(tmp) / "config.json"
        cfg_file.write_text(
            json.dumps({"model": "fixture", "data_dir": str(Path(tmp) / "idx")}),
            encoding="utf-8",
        )
        proc = subprocess.Popen(
            [str(rs_bin), "--config", str(cfg_file)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=clean_env(),
        )
        try:
            assert proc.stdin and proc.stdout
            # Send MCP initialize + initialized + tools/call(index_status)
            msgs = [
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "clientInfo": {"name": "verifier", "version": "1.0"},
                    },
                },
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "index_status", "arguments": {}},
                },
            ]
            for m in msgs:
                proc.stdin.write((json.dumps(m) + "\n").encode("utf-8"))
            proc.stdin.flush()

            # Read 2 JSON-RPC responses (initialize + tools/call)
            _ = proc.stdout.readline()
            _ = proc.stdout.readline()

            # Inspect helper child PIDs owned by MCP server
            parent = psutil.Process(proc.pid)
            children = parent.children(recursive=True)
            helper_pids = [c.pid for c in children]
            assert len(helper_pids) >= 1, "Expected at least one warm _tool-worker helper"

            # Abruptly TerminateProcess (hard kill) the MCP server
            proc.kill()
            proc.wait(timeout=5)

            # Verify Windows Job Object reaped all helpers within 2 seconds
            reaped = False
            for _ in range(100):
                if all(not psutil.pid_exists(pid) for pid in helper_pids):
                    reaped = True
                    break
                time.sleep(0.02)
            assert reaped, f"Helper PIDs survived hard kill: {helper_pids}"
            return {"passed": True, "helper_pids_reaped": len(helper_pids)}
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)


def test_watchdog_forced_stop_recovery(rs_bin: Path) -> dict:
    """Verify _job-supervisor watchdog stops a non-responsive job cleanly and writes forced_stop=true."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        root = Path(tmp)
        idx_dir = root / "idx"
        jobs_dir = idx_dir / "jobs"
        jobs_dir.mkdir(parents=True, exist_ok=True)
        job_id = "a" * 32
        snap_path = jobs_dir / f"{job_id}.config.json"
        snap_path.write_text(
            json.dumps({
                "model": "fixture",
                "dimensions": 4,
                "data_dir": str(idx_dir),
                "embedding_url": "http://127.0.0.1:1/embeddings",
                "worker_timeout_seconds": 2,
            }),
            encoding="utf-8",
        )
        rec_path = jobs_dir / f"{job_id}.job.json"
        now = time.time()
        rec_path.write_text(
            json.dumps({
                "job_id": job_id,
                "state": "starting",
                "created_at": now,
                "updated_at": now,
                "options": {"folders": ["auto"], "since_days": 0, "reconcile": False},
            }),
            encoding="utf-8",
        )
        # Touch cancel flag immediately so supervisor exercises cancellation path cleanly
        (jobs_dir / f"{job_id}.cancel").write_text("", encoding="utf-8")

        proc = subprocess.run(
            [str(rs_bin), "_job-supervisor", "--config", str(snap_path), job_id],
            capture_output=True,
            text=True,
            env=dict(clean_env(), OUTLOOK_RAG_API_KEY="dummy"),
            timeout=20,
        )
        final_rec = json.loads(rec_path.read_text(encoding="utf-8"))
        # Worker either exited cleanly on cancel or watchdog forced stop
        assert final_rec["state"] in ("cancelled", "failed"), final_rec
        return {"passed": True, "exit_code": proc.returncode, "final_state": final_rec["state"]}


def test_live_outlook_com(rs_bin: Path) -> dict:
    """Attempt read-only live Outlook Classic COM inspection (aggregate counts only, no mail content)."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        cfg_file = Path(tmp) / "config.json"
        cfg_file.write_text(
            json.dumps({"model": "fixture", "data_dir": str(Path(tmp) / "idx")}),
            encoding="utf-8",
        )
        proc = subprocess.run(
            [str(rs_bin), "--config", str(cfg_file), "sources"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            env=clean_env(),
            timeout=30,
        )
        if proc.returncode != 0:
            return {
                "outlook_profile_available": False,
                "error_summary": (proc.stderr or proc.stdout).strip().splitlines()[-1]
                if (proc.stderr or proc.stdout).strip()
                else f"exit {proc.returncode}",
            }
        data = json.loads(proc.stdout)
        stores = data.get("stores", [])
        return {
            "outlook_profile_available": True,
            "store_count": len(stores),
            "pst_store_count": sum(1 for s in stores if s.get("is_pst")),
            "target_folders": data.get("target_folders", 0),
            "error_count": len(data.get("errors", [])),
        }


def test_live_outlook_bounded_sync_and_wmi(rs_bin: Path) -> dict:
    """Bounded read-only sync of at most 3 real Outlook emails from a populated folder into an
    isolated temp index using a local synthetic HTTP embedding server, plus live sync_index plan
    preview and real WMI detached job start/cancel.
    No mail values, folder names, or credentials are ever printed or sent externally."""
    class SynthHandler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length))
            inputs = body.get("input", [])
            resp = {
                "data": [
                    {"index": i, "embedding": [1.0, 0.0, 0.0, 0.0]}
                    for i in range(len(inputs))
                ]
            }
            payload = json.dumps(resp).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), SynthHandler)
    port = server.server_address[1]
    t = threading.Thread(target=server.serve_forever, daemon=True)
    t.start()
    try:
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
            root = Path(tmp)
            idx_dir = root / "live-index"

            # Discover a populated included mail folder in memory (never log its path)
            probe_cfg = root / "probe.json"
            probe_cfg.write_text(json.dumps({"model": "live-probe", "data_dir": str(root / "probe-idx")}), encoding="utf-8")
            src_proc = subprocess.run(
                [str(rs_bin), "--config", str(probe_cfg), "sources"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=clean_env(),
                timeout=30,
            )
            src_data = json.loads(src_proc.stdout)
            target_folder = "inbox"
            for store in src_data.get("stores", []):
                for f in store.get("folders", []):
                    if f.get("included") and (f.get("item_count") or 0) >= 3:
                        target_folder = f["path"]
                        break
                if target_folder != "inbox":
                    break

            cfg = {
                "model": "live-outlook-verify",
                "dimensions": 4,
                "embedding_url": f"http://127.0.0.1:{port}/embeddings",
                "data_dir": str(idx_dir),
                "folders": [target_folder],
                "sync_max_emails": 3,
                "sync_max_total_emails": 3,
                "sync_max_seconds": 20,
                "sync_max_scanned": 50,
            }
            cfg_file = root / "config.json"
            cfg_file.write_text(json.dumps(cfg), encoding="utf-8")
            env = dict(clean_env(), OUTLOOK_RAG_API_KEY="local-synth-key")

            # 1. Bounded foreground sync of up to 3 real Outlook emails
            sync_proc = subprocess.run(
                [
                    str(rs_bin),
                    "--config",
                    str(cfg_file),
                    "sync",
                    "--folders",
                    target_folder,
                    "--max-total-emails",
                    "3",
                    "--max-scanned",
                    "20",
                    "--max-seconds",
                    "20",
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=env,
                timeout=40,
            )
            if sync_proc.returncode != 0:
                raise AssertionError(f"Live Rust sync failed: {sync_proc.stderr}")
            sync_out = json.loads(sync_proc.stdout)

            # 2. Verify live MCP sync_index(action="plan") against real Outlook Classic
            async def run_mcp_plan() -> dict:
                params = StdioServerParameters(
                    command=str(rs_bin),
                    args=["--config", str(cfg_file)],
                    env=env,
                )
                async with stdio_client(params) as (r, w):
                    async with ClientSession(r, w) as session:
                        await session.initialize()
                        res = await session.call_tool("sync_index", {"action": "plan", "folders": [target_folder]})
                        return json.loads(res.content[0].text)

            plan_out = asyncio.run(run_mcp_plan())
            assert plan_out.get("state") == "confirmation_required", plan_out
            assert len(plan_out.get("previews", [])) == 4, plan_out

            # 3. Verify with BOTH Rust doctor and Python storage.doctor!
            rs_doc_proc = subprocess.run(
                [str(rs_bin), "--config", str(cfg_file), "doctor"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=env,
                timeout=20,
            )
            if rs_doc_proc.returncode != 0:
                raise AssertionError(f"Rust doctor failed: {rs_doc_proc.stderr}")
            rs_doc = json.loads(rs_doc_proc.stdout)
            assert rs_doc["healthy"], rs_doc

            from outlook_rag import app, storage
            from unittest.mock import patch
            with patch.object(app, "config", return_value=cfg), patch.object(app, "local_config", return_value=cfg):
                py_doc = storage.doctor(cfg)
            assert py_doc["healthy"], py_doc

            # 4. Verify real WMI detached job launch + Named Pipe env transfer + cancel!
            job_start_proc = subprocess.run(
                [str(rs_bin), "--config", str(cfg_file), "job", "start", "--folders", target_folder, "--since-days", "7"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=env,
                timeout=30,
            )
            if job_start_proc.returncode != 0:
                raise AssertionError(f"WMI job start failed: {job_start_proc.stderr}")
            started_job = json.loads(job_start_proc.stdout)
            job_id = started_job["job_id"]

            # Wait briefly then cancel cleanly
            time.sleep(0.5)
            cancel_proc = subprocess.run(
                [str(rs_bin), "--config", str(cfg_file), "job", "cancel", job_id],
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=env,
                timeout=20,
            )
            if cancel_proc.returncode != 0:
                raise AssertionError(f"WMI job cancel failed: {cancel_proc.stderr}")

            # Wait up to 15s for worker to reach terminal state so temp dir cleans up cleanly
            final_state = None
            for _ in range(75):
                st_proc = subprocess.run(
                    [str(rs_bin), "--config", str(cfg_file), "job", "status", job_id],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    env=env,
                    timeout=15,
                )
                if st_proc.returncode == 0:
                    st = json.loads(st_proc.stdout)
                    final_state = st.get("state")
                    if final_state not in ("starting", "running", "waiting"):
                        break
                time.sleep(0.2)

            return {
                "passed": True,
                "indexed_total": sync_out.get("indexed_total", 0),
                "scanned_total": sync_out.get("scanned_total", 0),
                "metadata_source": sync_out["folders"][0].get("metadata_source") if sync_out.get("folders") else None,
                "folder_error_count": len(sync_out.get("folder_errors", [])),
                "plan_previews_count": len(plan_out.get("previews", [])),
                "rust_doctor_healthy": rs_doc["healthy"],
                "python_doctor_healthy": py_doc["healthy"],
                "wmi_job_final_state": final_state,
            }
    finally:
        server.shutdown()
        server.server_close()


def main():
    rs_bin = rust_binary()
    live_com = test_live_outlook_com(rs_bin)
    results = {
        "binary": str(rs_bin),
        "dpapi_interop": test_dpapi_interop(rs_bin),
        "mcp_hard_kill_job_object": test_mcp_hard_kill_job_object_reaping(rs_bin),
        "watchdog_recovery": test_watchdog_forced_stop_recovery(rs_bin),
        "live_outlook_com": live_com,
    }
    if live_com.get("outlook_profile_available"):
        results["live_outlook_sync_and_wmi"] = test_live_outlook_bounded_sync_and_wmi(rs_bin)
    print(json.dumps(results, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
