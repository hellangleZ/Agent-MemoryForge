#!/usr/bin/env python3
"""Two-way Redis queue interoperability test: Python queue.py <-> Rust RedisDistillQueue.

Uses FakeRedisServer from parity-tests
so no external Redis is required, and runs Python's real redis-py client against it.
"""
from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

spec = importlib.util.spec_from_file_location("_amf_parity_helpers", ROOT / "parity-tests" / "_helpers.py")
helpers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helpers)
sys.path.insert(0, str(helpers.python_reference_root()))

from agent_runtime.memory_distill import queue as pyq  # noqa: E402
from agent_runtime.memory_distill.distill_settings import MemoryDistillSettings  # noqa: E402
from agent_runtime.memory_distill.job_schema import DistillJob, new_job  # noqa: E402

DRIVER = Path(os.getenv("AMF_QUEUE_INTEROP_DRIVER", ROOT / "target/debug/examples/queue_interop_driver"))


def py_settings(port: int, enabled: bool = True) -> MemoryDistillSettings:
    return MemoryDistillSettings(
        enabled=enabled,
        redis_host="127.0.0.1",
        redis_port=port,
        redis_db=0,
        queue_key="am:distill:queue",
        dedupe_set_key="am:distill:dedupe",
        dedupe_ttl_s=3600,
        job_result_prefix="am:distill:job:",
        job_result_ttl_s=600,
        max_attempts=2,
        worker_lease_ttl_s=60,
    )


def rust_cmd(env: dict, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run([str(DRIVER), *args], env=env, capture_output=True, text=True, check=True, timeout=20)


def main() -> int:
    srv = helpers.FakeRedisServer().start()
    try:
        settings = py_settings(srv.port)
        env = dict(os.environ)
        env.update(
            {
                "REDIS_HOST": "127.0.0.1",
                "REDIS_PORT": str(srv.port),
                "REDIS_DB": "0",
                "MEMORY_DISTILL_ENABLED": "1",
                "MEMORY_DISTILL_QUEUE_KEY": settings.queue_key,
                "MEMORY_DISTILL_DEDUPE_SET_KEY": settings.dedupe_set_key,
                "MEMORY_DISTILL_JOB_RESULT_PREFIX": settings.job_result_prefix,
                "MEMORY_DISTILL_MAX_ATTEMPTS": "2",
            }
        )

        # 1. Python enqueue -> Rust pop/heartbeat/ack.
        j1 = new_job(
            tenant_id="t_py2rs", workspace_id="ws1", user_id="u1", conversation_id="c1",
            round_id=1, messages=[{"role": "user", "content": "hello"}], last_user="hello", assistant_answer="ok",
        )
        res = pyq.enqueue_distill_job(settings=settings, job=j1)
        assert res["status"] == "queued", res
        # Duplicate Python enqueue skipped by dedupe set.
        assert pyq.enqueue_distill_job(settings=settings, job=j1)["status"] == "skipped"

        popped = json.loads(rust_cmd(env, "pop", "rust-w1", "1").stdout)
        assert popped["job_id"] == j1.job_id, popped
        assert rust_cmd(env, "heartbeat", j1.job_id, "rust-w1").stdout.strip() == "true"
        # Python recover_processing_jobs must not steal a live Rust lease.
        assert pyq.recover_processing_jobs(settings=settings, worker_id="py-recovery") == 0
        # Python ack with DistillJob parsed from Rust JSON bytes works byte-identically.
        py_j1 = DistillJob.from_json(json.dumps(popped, ensure_ascii=False))
        assert pyq.ack_distill_job(settings=settings, job=py_j1, worker_id="rust-w1") == 1
        assert srv.resp_command("LLEN", "am:distill:queue:processing:rust-w1") == 0
        assert srv.resp_command("GET", f"am:distill:queue:processing:lease:{j1.job_id}") is None

        # 2. Rust enqueue -> Python pop/recover/ack/requeue/dlq.
        j2 = new_job(
            tenant_id="t_rs2py", workspace_id="ws2", user_id="u2", conversation_id="c2",
            round_id=2, messages=[{"role": "user", "content": "世界"}], last_user="世界", assistant_answer="好",
        )
        out = rust_cmd(env, "enqueue", j2.to_json()).stdout
        assert json.loads(out)["status"] == "queued"
        # Rust duplicate enqueue skipped.
        assert json.loads(rust_cmd(env, "enqueue", j2.to_json()).stdout)["reason"] == "duplicate"
        py_popped = pyq.pop_distill_job(settings=settings, timeout_s=0, worker_id="py-w1")
        assert py_popped is not None and py_popped.job_id == j2.job_id and py_popped.last_user == "世界"

        # Rust recover must not steal Python live lease; after deleting lease it reclaims.
        assert rust_cmd(env, "recover", "rust-recovery").stdout.strip() == "0"
        srv.resp_command("DEL", f"am:distill:queue:processing:lease:{j2.job_id}")
        assert int(rust_cmd(env, "recover", "rust-recovery").stdout.strip()) >= 1

        # Re-pop in Rust, requeue retryable -> Python sees attempt=1, then max-attempt -> DLQ.
        rp = json.loads(rust_cmd(env, "pop", "rust-w2", "1").stdout)
        assert rp["job_id"] == j2.job_id
        rust_cmd(env, "requeue", json.dumps(rp, ensure_ascii=False), "rust-w2")
        py_retry = pyq.pop_distill_job(settings=settings, timeout_s=0, worker_id="py-w2")
        assert py_retry is not None and py_retry.attempt == 1, py_retry
        pyq.requeue_with_backoff(settings=settings, job=py_retry, error="retry limit", worker_id="py-w2")
        assert srv.resp_command("LLEN", f"{settings.queue_key}:dlq") == 1
        result_doc = pyq._redis_client(settings).get(f"{settings.job_result_prefix}{j2.job_id}")
        assert json.loads(result_doc)["ok"] is False

        # 3. Rust non-retryable dead_letter_job recorded with non_retryable=true and TTL set.
        j3 = new_job(
            tenant_id="t_dlq", workspace_id="ws3", user_id="u3", conversation_id="c3",
            round_id=3, messages=[], last_user="x", assistant_answer="y",
        )
        rust_cmd(env, "enqueue", j3.to_json())
        rp3 = json.loads(rust_cmd(env, "pop", "rust-w3", "1").stdout)
        rust_cmd(env, "dlq", json.dumps(rp3, ensure_ascii=False), "rust-w3", "401 unauthorized")
        assert srv.resp_command("LLEN", f"{settings.queue_key}:dlq") == 2
        assert pyq._redis_client(settings).ttl(f"{settings.job_result_prefix}{j3.job_id}") > 0

        print("redis_queue_interop: ALL PASS (Python<->Rust enqueue/pop/lease/heartbeat/ack/recover/requeue/DLQ)")
        return 0
    finally:
        srv.stop()


if __name__ == "__main__":
    raise SystemExit(main())
