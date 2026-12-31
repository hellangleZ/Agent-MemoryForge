from __future__ import annotations

import os
import re
import hashlib
from pathlib import Path


_SCOPE_RE = re.compile(r"[^a-zA-Z0-9_.-]+")


def _safe_scope_part(value: str) -> str:
    text = (value or "").strip()
    if not text:
        return "unknown"
    safe = _SCOPE_RE.sub("_", text).strip("._-") or "unknown"
    digest = hashlib.sha256(text.encode("utf-8")).hexdigest()[:12]
    prefix = safe[:80]
    return f"{prefix}--{digest}"


def default_file_root() -> Path:
    root = (os.getenv("AGENT_MEMORY_FILE_ROOT") or "").strip()
    if root:
        return Path(root).expanduser()
    return Path("~/.agent_memory_service/workspaces").expanduser()


def workspace_root(*, tenant_id: str, workspace_id: str) -> Path:
    t = _safe_scope_part(tenant_id)
    ws = _safe_scope_part(workspace_id)
    return default_file_root() / f"t_{t}__ws_{ws}"


def safe_path_part(value: str, *, fallback: str = "item", prefix_len: int = 40) -> str:
    """Readable, collision-resistant directory/file component for one path segment."""
    text = str(value or "").strip()
    digest = hashlib.sha256(text.encode("utf-8")).hexdigest()[:32]
    prefix = _SCOPE_RE.sub("_", text)[:prefix_len].strip("._-") or fallback
    return f"{prefix}--{digest}"


def validate_private_id(value: str, *, field_name: str) -> str:
    """Validate an opaque user-supplied conversation or task identifier."""
    text = str(value or "").strip()
    if (
        not text
        or len(text) > 200
        or text in {".", ".."}
        or any(ch in text for ch in ("/", "\\", "\x00", "\r", "\n"))
    ):
        raise ValueError(f"Invalid {field_name}")
    return text


def safe_workspace_path(
    *, root: Path, relative_path: str, require_md: bool = True
) -> Path:
    rel = (relative_path or "").strip().lstrip("/").replace("\\", "/")
    if (
        not rel
        or rel == ".."
        or rel.startswith("../")
        or rel.endswith("/..")
        or "/../" in rel
    ):
        raise ValueError("Invalid path")
    if require_md and not rel.lower().endswith(".md"):
        raise ValueError("Only .md files are allowed")

    candidate = (root / rel).resolve()
    root_resolved = root.resolve()
    try:
        candidate.relative_to(root_resolved)
    except ValueError as exc:
        raise ValueError("Path escapes workspace root") from exc
    return candidate
