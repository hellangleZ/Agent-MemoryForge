from __future__ import annotations

import json
import threading
import time
import uuid
from dataclasses import asdict
from typing import Any, Dict, Optional, Tuple

import redis

from agent_runtime.memory_distill.distill_settings import MemoryDistillSettings
from agent_runtime.memory_distill.job_schema import DistillJob

_CLIENTS_LOCK = threading.Lock()
_CLIENTS: Dict[Tuple[str, int, int, int], redis.Redis] = {}
_PROCESS_WORKER_ID = uuid.uuid4().hex

_ENQUEUE_ONCE_SCRIPT = """
local added = redis.call('SADD', KEYS[2], ARGV[1])
redis.call('EXPIRE', KEYS[2], tonumber(ARGV[3]))
if added == 1 then
  redis.call('RPUSH', KEYS[1], ARGV[2])
end
return added
"""

# KEYS: 1=src processing list, 2=dest list, 3=lease hash key
# ARGV: 1=stored raw payload, 2=new payload, 3=worker_id, 4=lease value to release
_MOVE_OWNED_JOB_SCRIPT = """
local removed = redis.call('LREM', KEYS[1], 1, ARGV[1])
if removed > 0 then
  redis.call('RPUSH', KEYS[2], ARGV[2])
  if redis.call('GET', KEYS[3]) == ARGV[4] then
    redis.call('DEL', KEYS[3])
  end
end
return removed
"""

# Remove job from caller's processing list on ack and release matching lease.
# KEYS: 1=processing list, 2=lease key
# ARGV: 1=raw payload, 2=worker_id
_ACK_SCRIPT = """
local removed = redis.call('LREM', KEYS[1], 1, ARGV[1])
if redis.call('GET', KEYS[2]) == ARGV[2] then
  redis.call('DEL', KEYS[2])
end
return removed
"""


def _redis_client(settings: MemoryDistillSettings) -> redis.Redis:
    key = (
        settings.redis_host,
        int(settings.redis_port),
        int(settings.redis_db),
        int(settings.redis_max_connections),
    )
    with _CLIENTS_LOCK:
        client = _CLIENTS.get(key)
        if client is not None:
            return client
        pool = redis.ConnectionPool(
            host=settings.redis_host,
            port=settings.redis_port,
            db=settings.redis_db,
            max_connections=settings.redis_max_connections,
            decode_responses=False,
        )
        client = redis.Redis(connection_pool=pool)
        _CLIENTS[key] = client
        return client


def enqueue_distill_job(
    *,
    settings: MemoryDistillSettings,
    job: DistillJob,
) -> Dict[str, Any]:
    """Enqueue distillation job; uses a dedupe set to prevent duplicates."""
    if not settings.enabled:
        return {"status": "skipped", "reason": "disabled"}

    client = _redis_client(settings)
    job_key = f"{job.job_id}".encode("utf-8")
    job_payload = job.to_json().encode("utf-8")

    added = int(
        client.eval(
            _ENQUEUE_ONCE_SCRIPT,
            2,
            settings.queue_key,
            settings.dedupe_set_key,
            job_key,
            job_payload,
            int(settings.dedupe_ttl_s),
        )
        or 0
    )
    if added <= 0:
        return {"status": "skipped", "reason": "duplicate", "job_id": job.job_id}

    return {"status": "queued", "job_id": job.job_id}


def _processing_key(settings: MemoryDistillSettings) -> str:
    return f"{settings.queue_key}:processing"


def _worker_id(worker_id: Optional[str] = None) -> str:
    return str(worker_id or _PROCESS_WORKER_ID)


def _worker_processing_key(settings: MemoryDistillSettings, worker_id: str) -> str:
    return f"{_processing_key(settings)}:{worker_id}"


def _job_lease_key(settings: MemoryDistillSettings, job_id: str) -> str:
    return f"{_processing_key(settings)}:lease:{job_id}"


def _lease_ttl(settings: MemoryDistillSettings) -> int:
    return max(30, int(getattr(settings, "worker_lease_ttl_s", 900) or 900))


def _acquire_lease(client: Any, settings: MemoryDistillSettings, job_id: str, worker_id: str) -> bool:
    key = _job_lease_key(settings, job_id)
    ttl = _lease_ttl(settings)
    try:
        return bool(client.set(key, worker_id, nx=True, ex=ttl))
    except TypeError:
        # Fallback for minimal Redis-like clients without nx support.
        try:
            existing = client.get(key)
        except Exception:
            return True
        existing_text = (
            existing.decode("utf-8") if isinstance(existing, bytes) else str(existing or "")
        )
        if existing is not None and existing_text != worker_id:
            return False
        client.set(key, worker_id, ex=ttl)
        return True


def _renew_lease(
    client: Any, settings: MemoryDistillSettings, job_id: str, worker_id: str
) -> bool:
    key = _job_lease_key(settings, job_id)
    try:
        current = client.get(key)
        current_text = current.decode("utf-8") if isinstance(current, bytes) else str(current or "")
        if current is not None and current_text == worker_id:
            client.expire(key, _lease_ttl(settings))
            return True
        if current is None:
            return bool(client.set(key, worker_id, nx=True, ex=_lease_ttl(settings)))
    except Exception:
        return False
    return False


def _release_lease(
    client: Any, settings: MemoryDistillSettings, job_id: str, worker_id: str
) -> None:
    key = _job_lease_key(settings, job_id)
    try:
        current = client.get(key)
        current_text = current.decode("utf-8") if isinstance(current, bytes) else str(current or "")
        if current is not None and current_text == worker_id:
            client.delete(key)
    except Exception:
        pass


def pop_distill_job(
    *,
    settings: MemoryDistillSettings,
    timeout_s: int = 5,
    worker_id: Optional[str] = None,
) -> Optional[DistillJob]:
    client = _redis_client(settings)
    wid = _worker_id(worker_id)
    processing_key = _worker_processing_key(settings, wid)
    try:
        raw: Optional[bytes] = client.brpoplpush(
            settings.queue_key,
            processing_key,
            timeout=timeout_s,
        )
    except redis.exceptions.TimeoutError:
        return None
    if not raw:
        return None
    job = DistillJob.from_json(raw)
    if not _acquire_lease(client, settings, job.job_id, wid):
        # Another live worker still holds the lease for this job id; return it to
        # the queue for later processing rather than processing concurrently.
        try:
            client.lrem(processing_key, 1, raw)
            client.rpush(settings.queue_key, raw)
        except Exception:
            pass
        return None
    try:
        client.sadd(f"{_processing_key(settings)}:workers", wid)
    except Exception:
        pass
    return job


def heartbeat_distill_job(
    *,
    settings: MemoryDistillSettings,
    job_id: str,
    worker_id: Optional[str] = None,
) -> bool:
    return _renew_lease(_redis_client(settings), settings, job_id, _worker_id(worker_id))


def ack_distill_job(
    *,
    settings: MemoryDistillSettings,
    job: DistillJob,
    worker_id: Optional[str] = None,
) -> int:
    """Acknowledge a processing job after success, DLQ, or explicit requeue."""

    client = _redis_client(settings)
    wid = _worker_id(worker_id)
    processing_key = _worker_processing_key(settings, wid)
    raw = job.to_json().encode("utf-8")
    removed = 0
    try:
        removed = int(
            client.eval(
                _ACK_SCRIPT, 2, processing_key, _job_lease_key(settings, job.job_id), raw, wid
            )
            or 0
        )
    except (AssertionError, NotImplementedError, AttributeError):
        removed = int(client.lrem(processing_key, 1, raw) or 0)
        _release_lease(client, settings, job.job_id, wid)
    if removed:
        return removed

    for item in client.lrange(processing_key, 0, -1):
        try:
            candidate = DistillJob.from_json(item)
        except Exception:
            continue
        if candidate.job_id != job.job_id:
            continue
        removed += int(client.lrem(processing_key, 1, item) or 0)
        _release_lease(client, settings, job.job_id, wid)
        break
    return removed


def recover_processing_jobs(
    *,
    settings: MemoryDistillSettings,
    max_jobs: int = 1000,
    worker_id: Optional[str] = None,
) -> int:
    """Move unacked processing jobs back to the main queue.

    Only reclaims the calling worker's own in-flight entries and orphaned
    per-worker queues whose leases have expired. Jobs held by live workers are
    never requeued. Also drains legacy shared `:processing` entries that have no
    active lease (e.g. written by a pre-upgrade worker that crashed).
    """

    client = _redis_client(settings)
    wid = _worker_id(worker_id)
    limit = max(0, int(max_jobs))
    if limit <= 0:
        return 0
    recovered = 0

    # 1. Own processing queue: reclaim only entries with no live delivery lease
    # (so another process sharing an explicit worker_id is never disturbed).
    own_key = _worker_processing_key(settings, wid)
    for item in list(client.lrange(own_key, 0, limit - 1)):
        if recovered >= limit:
            break
        try:
            jid = DistillJob.from_json(item).job_id
        except Exception:
            jid = ""
        if jid and _renew_or_check_live_lease(client, settings, jid):
            continue
        recovered += _requeue_raw_without_duplicate(
            client, own_key, settings.queue_key, item, item, jid, wid, settings
        )

    # 2. Other per-worker processing queues: recover only items with no live lease.
    try:
        worker_keys = client.smembers(f"{_processing_key(settings)}:workers") or set()
    except Exception:
        worker_keys = set()
    for wkey in sorted(worker_keys):
        if recovered >= limit:
            break
        wkey_text = wkey.decode("utf-8") if isinstance(wkey, bytes) else str(wkey)
        if not wkey_text or wkey_text == wid:
            continue
        pkey = _worker_processing_key(settings, wkey_text)
        for item in list(client.lrange(pkey, 0, limit - 1)):
            if recovered >= limit:
                break
            try:
                candidate = DistillJob.from_json(item)
            except Exception:
                continue
            if _renew_or_check_live_lease(client, settings, candidate.job_id):
                continue
            recovered += _requeue_raw_without_duplicate(
                client,
                pkey,
                settings.queue_key,
                item,
                item,
                candidate.job_id,
                wkey_text,
                settings,
            )

    # 3. Legacy shared processing list from older deployments (no per-job lease).
    legacy_key = _processing_key(settings)
    for item in list(client.lrange(legacy_key, 0, limit - 1)):
        if recovered >= limit:
            break
        try:
            client.lrem(legacy_key, 1, item)
        except Exception:
            continue
        client.rpush(settings.queue_key, item)
        recovered += 1

    return recovered


def _renew_or_check_live_lease(client: Any, settings: MemoryDistillSettings, job_id: str) -> bool:
    key = _job_lease_key(settings, job_id)
    try:
        current = client.get(key)
        if current is not None:
            # Read-only check: never extend another worker's lease TTL here.
            return True
    except Exception:
        # On Redis errors, fail safe by not reclaiming potentially live jobs.
        return True
    return False


def _requeue_raw_without_duplicate(
    client: Any,
    src_key: str,
    dest_key: Any,
    raw: bytes,
    new_payload: bytes,
    job_id: str,
    worker_id: str,
    settings: MemoryDistillSettings,
) -> int:
    lease_key = _job_lease_key(settings, job_id) if job_id else ""
    try:
        return int(
            client.eval(
                _MOVE_OWNED_JOB_SCRIPT,
                3,
                src_key,
                dest_key,
                lease_key or "_unused_lease",
                raw,
                new_payload,
                worker_id,
                worker_id,
            )
            or 0
        )
    except (AssertionError, NotImplementedError, AttributeError):
        removed = int(client.lrem(src_key, 1, raw) or 0)
        if removed:
            client.rpush(dest_key, new_payload)
            if job_id:
                _release_lease(client, settings, job_id, worker_id)
        return removed


def record_job_result(
    *,
    settings: MemoryDistillSettings,
    job_id: str,
    result: Dict[str, Any],
    ok: bool,
) -> None:
    client = _redis_client(settings)
    key = f"{settings.job_result_prefix}{job_id}".encode("utf-8")
    payload = {
        "ok": ok,
        "result": result,
        "ts_s": time.time(),
    }
    client.set(key, json.dumps(payload, ensure_ascii=False).encode("utf-8"), ex=settings.job_result_ttl_s)


def dead_letter_job(
    *,
    settings: MemoryDistillSettings,
    job: DistillJob,
    error: str,
    worker_id: Optional[str] = None,
) -> None:
    """Send a job straight to the DLQ without further retries (non-retryable error)."""
    client = _redis_client(settings)
    wid = _worker_id(worker_id)
    src_key = _worker_processing_key(settings, wid)
    dlq_key = f"{settings.queue_key}:dlq".encode("utf-8")
    raw = job.to_json().encode("utf-8")
    moved = _requeue_raw_without_duplicate(
        client, src_key, dlq_key, raw, raw, job.job_id, wid, settings
    )
    if moved <= 0:
        # Entry already left our processing list (e.g. recovered by lease expiry
        # or legacy shared list); move from legacy shared list if still there.
        legacy_key = _processing_key(settings)
        moved = _requeue_raw_without_duplicate(
            client, legacy_key, dlq_key, raw, raw, job.job_id, wid, settings
        )
    _ = moved  # If already moved by another actor, it is already on a destination list.
    record_job_result(
        settings=settings,
        job_id=job.job_id,
        result={"status": "failed", "error": error, "attempt": int(job.attempt), "non_retryable": True},
        ok=False,
    )


def requeue_with_backoff(
    *,
    settings: MemoryDistillSettings,
    job: DistillJob,
    error: str,
    worker_id: Optional[str] = None,
) -> None:
    client = _redis_client(settings)
    wid = _worker_id(worker_id)
    src_key = _worker_processing_key(settings, wid)

    attempt = int(job.attempt) + 1
    updated = DistillJob(
        **{**asdict(job), "attempt": attempt},
    )

    if attempt >= settings.max_attempts:
        dlq_key = f"{settings.queue_key}:dlq".encode("utf-8")
        moved = _requeue_raw_without_duplicate(
            client,
            src_key,
            dlq_key,
            job.to_json().encode("utf-8"),
            updated.to_json().encode("utf-8"),
            job.job_id,
            wid,
            settings,
        )
        if moved <= 0:
            moved = _requeue_raw_without_duplicate(
                client,
                _processing_key(settings),
                dlq_key,
                job.to_json().encode("utf-8"),
                updated.to_json().encode("utf-8"),
                job.job_id,
                wid,
                settings,
            )
        if moved <= 0:
            ack_distill_job(settings=settings, job=job, worker_id=wid)
        record_job_result(
            settings=settings,
            job_id=job.job_id,
            result={"status": "failed", "error": error, "attempt": attempt},
            ok=False,
        )
        return

    moved = _requeue_raw_without_duplicate(
        client,
        src_key,
        settings.queue_key,
        job.to_json().encode("utf-8"),
        updated.to_json().encode("utf-8"),
        job.job_id,
        wid,
        settings,
    )
    if moved <= 0:
        moved = _requeue_raw_without_duplicate(
            client,
            _processing_key(settings),
            settings.queue_key,
            job.to_json().encode("utf-8"),
            updated.to_json().encode("utf-8"),
            job.job_id,
            wid,
            settings,
        )
    if moved <= 0:
        ack_distill_job(settings=settings, job=job, worker_id=wid)
