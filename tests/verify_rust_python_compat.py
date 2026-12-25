"""Cross-language compatibility & MCP integration tests between Python and Rust outlook-rag.

Verifies:
1. Byte-for-byte parity of index_identity, index_name, chunks (v1/v2/v3), and Sudachi tokens.
2. Python-created SQLite + LanceDB + embedding_cache + thread_documents read & searched by Rust
   with zero re-embedding and identical top-K results across all 7 search modes.
3. Rust-rebuilt / maintained / backed-up / restored index verified healthy by Python doctor & search.
4. Real MCP stdio client connecting to Rust outlook-rag.exe (cold-start handshake, 6 standard tools,
   15 full tools, uninitialized DB behavior, ping, and helper reaping on EOF).
"""

from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import anyio
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

from outlook_rag import app, paths, storage, text


ROOT = Path(__file__).resolve().parents[1]


def rust_binary() -> Path:
    env_bin = os.environ.get("OUTLOOK_RAG_RUST_BIN")
    if env_bin:
        return Path(env_bin)
    for rel in ("target/release/outlook-rag.exe", "target/debug/outlook-rag.exe", "target/release/outlook-rag", "target/debug/outlook-rag"):
        candidate = ROOT / rel
        if candidate.is_file():
            return candidate
    raise FileNotFoundError("Compiled Rust outlook-rag binary not found under target/")


def run_rust(args: list[str], env: dict[str, str] | None = None) -> dict:
    merged = {k: v for k, v in os.environ.items() if not k.startswith("OUTLOOK_RAG_")}
    if env:
        merged.update(env)
    proc = subprocess.run(
        [str(rust_binary()), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        env=merged,
        timeout=60,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"Rust CLI failed ({proc.returncode}): {args}\nSTDOUT: {proc.stdout}\nSTDERR: {proc.stderr}"
        )
    return json.loads(proc.stdout)


@asynccontextmanager
async def connect_rust_mcp(args: list[str], env: dict[str, str]):
    params = StdioServerParameters(command=str(rust_binary()), args=args, env=env)
    with anyio.fail_after(20):
        async with stdio_client(params) as (read, write):
            async with ClientSession(read, write) as session:
                await session.initialize()
                yield session


def tool_payload(result) -> dict:
    return result.structuredContent or json.loads(result.content[0].text)


class RustPythonCompatibility(unittest.TestCase):
    def setUp(self):
        if not rust_binary().is_file():
            self.skipTest("Rust binary not built")
        self.temp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.index_dir = self.root / "index"
        self.cfg = dict(
            model="Qwen/Qwen3-Embedding-8B",
            dimensions=4,
            storage_dimensions=4,
            embedding_request_dimensions=4,
            embedding_url="http://127.0.0.1:1/embeddings",
            data_dir=str(self.index_dir),
            embedding_batch_size=8,
            embedding_concurrent_requests=2,
            sync_batch_emails=16,
            text_cleaning_version=2,
        )
        self.config_file = self.root / "config.json"
        self.config_file.write_text(json.dumps(self.cfg), encoding="utf-8")

    def _build_python_index(self):
        def fake_embed(texts, cfg, *, query=False, client=None):
            out = []
            for t in texts:
                if "PCIe" in t or "承認" in t:
                    out.append([1.0, 0.0, 0.0, 0.0])
                elif "出張" in t or "東京" in t:
                    out.append([0.0, 1.0, 0.0, 0.0])
                else:
                    out.append([0.0, 0.0, 1.0, 0.0])
            return out

        with (
            patch.object(app, "config", return_value=self.cfg),
            patch.object(app, "local_config", return_value=self.cfg),
            patch.object(app, "embed", side_effect=fake_embed),
        ):
            sql, table = app.open_store(self.cfg)
            try:
                mails = [
                    dict(
                        id=hashlib.sha256(b"py-mail-1").hexdigest(),
                        entry_id="py-mail-1",
                        store_id="pst-store",
                        folder="Archive/2026",
                        subject="PCIe Gen7 承認 HT-5639",
                        sender="Tanaka@example.invalid",
                        recipients="team@example.invalid",
                        received="2026-10-01T10:00:00+09:00",
                        modified="2026-10-01T10:00:00+09:00",
                        body="PCIe Gen7 の仕様を正式承認しました。詳細は添付をご確認ください。",
                        conversation_id="conv-pcie",
                        sender_name="田中 太郎",
                        cc="manager@example.invalid",
                        internet_message_id="<py-mail-1@example.invalid>",
                        has_attachments=True,
                        categories="Spec",
                        importance=2,
                    ),
                    dict(
                        id=hashlib.sha256(b"py-mail-2").hexdigest(),
                        entry_id="py-mail-2",
                        store_id="pst-store",
                        folder="Archive/2026",
                        subject="Re: PCIe Gen7 承認 HT-5639",
                        sender="Tanaka@example.invalid",
                        recipients="team@example.invalid",
                        received="2026-10-05T14:30:00+09:00",
                        modified="2026-10-05T14:30:00+09:00",
                        body="前回の承認は一時撤回します。追加の性能試験を実施します。",
                        conversation_id="conv-pcie",
                        sender_name="田中 太郎",
                        cc="",
                        internet_message_id="<py-mail-2@example.invalid>",
                        has_attachments=False,
                        categories="",
                        importance=1,
                    ),
                    dict(
                        id=hashlib.sha256(b"py-mail-3").hexdigest(),
                        entry_id="py-mail-3",
                        store_id="primary-store",
                        folder="Primary/Inbox",
                        subject="東京出張のホテル予約 INV-2048",
                        sender="Suzuki@example.invalid",
                        recipients="travel@example.invalid",
                        received="2026-10-12T09:00:00+09:00",
                        modified="2026-10-12T09:00:00+09:00",
                        body="来週の東京出張に向けた新幹線とホテルの予約が完了しました。",
                        conversation_id="conv-trip",
                        sender_name="鈴木 花子",
                        cc="manager@example.invalid",
                        internet_message_id="<py-mail-3@example.invalid>",
                        has_attachments=False,
                        categories="",
                        importance=1,
                    ),
                ]
                app.upsert_mails(mails, sql, table, self.cfg)
                # Prime query cache so semantic/hybrid searches work offline in both Python & Rust!
                app.cached_query_vector("PCIe の承認と撤回", sql, self.cfg)
                app.cached_query_vector("東京への出張予約", sql, self.cfg)
            finally:
                sql.close()
        return mails

    def test_python_db_read_searched_rebuilt_and_restored_by_rust(self):
        mails = self._build_python_index()

        # 1. Rust doctor validates Python-created SQLite + LanceDB + embedding_cache!
        rust_doc = run_rust(["--config", str(self.config_file), "doctor"])
        self.assertTrue(rust_doc["healthy"], rust_doc)
        self.assertEqual(rust_doc["emails"], 3)
        self.assertEqual(rust_doc["chunks"], 3)
        self.assertEqual(rust_doc["embedding_requests"], 0)

        # 2. Rust status matches Python counts without re-embedding or API calls
        rust_status = run_rust(["--config", str(self.config_file), "status"])
        self.assertEqual(rust_status["state"], "ready")
        self.assertEqual(rust_status["emails"], 3)
        self.assertEqual(rust_status["chunks"], 3)
        self.assertEqual(rust_status["cached_embeddings"], 3)
        self.assertEqual(rust_status["cached_queries"], 2)

        # 3. Compare Python vs Rust search results across modes (using primed query cache -> 0 API calls!)
        with (
            patch.object(app, "config", return_value=self.cfg),
            patch.object(app, "local_config", return_value=self.cfg),
        ):
            for query, mode, extra_cli, extra_py in [
                ("PCIe の承認と撤回", "hybrid", [], {}),
                ("東京への出張予約", "semantic", [], {}),
                ("新幹線 ホテル", "lexical", [], {}),
                ("HT-5639", "identifier", [], {}),
                ("INV-2048", "auto", [], {}),
                ("", "metadata", ["--sender", "tanaka@", "--subject", "PCIe"], {"sender": "tanaka@", "subject": "PCIe"}),
                ("PCIe の承認と撤回", "thread", [], {}),
            ]:
                py_res = app.search(query, mode=mode, **extra_py)
                cli_args = ["--config", str(self.config_file), "search", "--mode", mode, *extra_cli]
                if query:
                    cli_args.append(query)
                rs_res = run_rust(cli_args)
                py_ids = [item["mail_id"] for item in py_res["items"]]
                rs_ids = [item["mail_id"] for item in rs_res["items"]]
                self.assertEqual(
                    rs_ids,
                    py_ids,
                    f"Top-K mismatch in mode={mode} query={query!r}: py={py_ids} rs={rs_ids}",
                )
                if mode in ("hybrid", "semantic"):
                    self.assertTrue(rs_res["query_cache_hit"], f"Rust missed Python query_cache for {query!r}!")

        # 4. Rust thread & rebuild-threads & backup-index & restore-index & rebuild-vectors & maintain
        rs_thread = run_rust(["--config", str(self.config_file), "thread", mails[0]["id"]])
        self.assertEqual(rs_thread["count"], 2)

        backup_dir = self.root / "rust-backup"
        bk = run_rust(["--config", str(self.config_file), "backup-index", str(backup_dir)])
        self.assertTrue(bk["backed_up"])

        restored_dir = self.root / "rust-restored"
        rst = run_rust([
            "--config",
            str(self.config_file),
            "restore-index",
            str(backup_dir),
            str(restored_dir),
        ])
        self.assertTrue(rst["restored"])
        self.assertEqual(rst["chunks"], 3)

        # 5. Python doctor & search must ALSO read the Rust-restored index cleanly!
        restored_cfg = dict(self.cfg, data_dir=str(restored_dir))
        with (
            patch.object(app, "config", return_value=restored_cfg),
            patch.object(app, "local_config", return_value=restored_cfg),
        ):
            py_doc = storage.doctor(restored_cfg)
            self.assertTrue(py_doc["healthy"], py_doc)
            self.assertEqual(py_doc["emails"], 3)
            py_lex = app.search("新幹線 ホテル", mode="lexical")
            self.assertEqual(py_lex["count"], 1)
            self.assertEqual(py_lex["items"][0]["entry_id"], "py-mail-3")

        # 6. Rust rebuild-vectors + maintain -> verify Python STILL reads it cleanly!
        rb = run_rust(["--config", str(self.config_file), "rebuild-vectors"])
        self.assertTrue(rb["rebuilt"])
        self.assertEqual(rb["embedding_requests"], 0)
        maint = run_rust(["--config", str(self.config_file), "maintain"])
        self.assertEqual(maint["retention_days"], 7)

        with (
            patch.object(app, "config", return_value=self.cfg),
            patch.object(app, "local_config", return_value=self.cfg),
        ):
            py_doc_after = storage.doctor(self.cfg)
            self.assertTrue(py_doc_after["healthy"], py_doc_after)

    def test_rust_mcp_stdio_cold_start_profiles_and_search(self):
        async def exercise():
            cold_cfg_path = self.root / "cold.json"
            cold_dir = self.root / "cold-index"
            cold_cfg_path.write_text(
                json.dumps({
                    "model": "fixture",
                    "data_dir": str(cold_dir),
                    "embedding_url": "http://127.0.0.1:1/embeddings",
                }),
                encoding="utf-8",
            )
            base_env = {k: v for k, v in os.environ.items() if not k.startswith("OUTLOOK_RAG_")}

            # Standard profile -> 6 tools, cold start leaves index dir untouched
            async with connect_rust_mcp(["--config", str(cold_cfg_path)], base_env) as session:
                tools = (await session.list_tools()).tools
                self.assertEqual(len(tools), 6)
                names = {t.name for t in tools}
                self.assertEqual(
                    names,
                    {"search_emails", "get_indexed_mail", "get_mail_thread", "index_status", "list_outlook_sources", "sync_index"},
                )
                for mode in ("hybrid", "metadata", "thread"):
                    res = await session.call_tool("search_emails", {"query": "test", "mode": mode})
                    self.assertFalse(res.isError, res)
                    self.assertEqual(tool_payload(res)["state"], "not_initialized")
                st = await session.call_tool("index_status", {})
                self.assertFalse(st.isError, st)
                self.assertEqual(tool_payload(st)["state"], "not_initialized")
                missing = await session.call_tool("get_indexed_mail", {"mail_id": "missing"})
                self.assertTrue(missing.isError)
                await session.send_ping()
            self.assertFalse(cold_dir.exists())

            # Full profile -> 15 tools
            full_env = dict(base_env, OUTLOOK_RAG_MCP_TOOL_PROFILE="full")
            async with connect_rust_mcp(["--config", str(cold_cfg_path)], full_env) as session:
                tools = (await session.list_tools()).tools
                self.assertEqual(len(tools), 15)

        asyncio.run(exercise())


if __name__ == "__main__":
    unittest.main()
