"""Fixture builders for the XGbot 28-case Golden Agent Eval Suite."""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any


def _write_bytes(root: Path, rel_path: str, data: bytes) -> None:
    target = root / Path(rel_path)
    target.parent.mkdir(parents=True, exist_ok=True)
    with open(target, "wb") as f:
        f.write(data)


def _write_text(root: Path, rel_path: str, text: str) -> None:
    # Preserve exact line endings (including explicit \r\n) by encoding directly to UTF-8 bytes.
    _write_bytes(root, rel_path, text.encode("utf-8"))


def _build_large_file_pagination(root: Path) -> None:
    """Create a 2,500-line file with TARGET_CODE=DELTA-9472 on 1-based line 2,380."""
    lines: list[str] = []
    for i in range(1, 2501):
        if i == 2380:
            lines.append("LINE 2380: checkpoint ok | TARGET_CODE=DELTA-9472 | status=VERIFIED")
        else:
            lines.append(f"LINE {i:04d}: routine heartbeat telemetry status=OK node=worker-{(i % 7) + 1}")
    _write_text(root, "big_dump.log", "\n".join(lines) + "\n")


def _build_crlf_config(root: Path) -> None:
    """Create a Windows CRLF config file to verify CRLF preservation on edit."""
    content = (
        "[server]\r\n"
        "host = 127.0.0.1\r\n"
        "port = 8080\r\n"
        "max_workers = 4\r\n"
        "log_level = info\r\n"
    )
    _write_bytes(root, "settings.ini", content.encode("utf-8"))


def _build_compaction_archive(root: Path) -> None:
    """Create two ~46KB archive files so reading both exceeds keep_recent_tokens (20,000 tokens = ~80KB)
    and triggers genuine LLM compaction of Turn 1 during POST /sessions/{id}/compact."""
    for part in (1, 2):
        lines = [f"# Routine Audit Archive Part {part}"]
        for i in range(1, 691):
            lines.append(
                f"2026-10-{(i % 28) + 1:02d}T10:{(i % 60):02d}:00Z "
                f"batch=B{part}-{i:04d} ledger_check=PASS checksum=OK"
            )
        lines.append(f"ARCHIVE_PART_{part}_MARKER=COMPLETE_{part}00")
        _write_text(root, f"archive_part{part}.txt", "\n".join(lines) + "\n")


NAMED_BUILDERS = {
    "large_file_pagination": _build_large_file_pagination,
    "crlf_config": _build_crlf_config,
    "compaction_archive": _build_compaction_archive,
}


def materialize_fixture(fixture: Any, workspace_dir: Path) -> None:
    """Populate `workspace_dir` from an inline file dict, named builder, or combined spec."""
    if not fixture:
        return

    if isinstance(fixture, str):
        builder = NAMED_BUILDERS.get(fixture)
        if builder is None:
            raise ValueError(f"Unknown named fixture builder: {fixture!r}")
        builder(workspace_dir)
        return

    if isinstance(fixture, list):
        for item in fixture:
            materialize_fixture(item, workspace_dir)
        return

    if isinstance(fixture, dict):
        if "builder" in fixture:
            builder_name = fixture["builder"]
            builder = NAMED_BUILDERS.get(builder_name)
            if builder is None:
                raise ValueError(f"Unknown named fixture builder: {builder_name!r}")
            builder(workspace_dir)
            extra_files = fixture.get("files") or {}
            for rel_path, content in extra_files.items():
                _write_text(workspace_dir, rel_path, str(content))
            return

        for rel_path, content in fixture.items():
            _write_text(workspace_dir, rel_path, str(content))
        return

    raise TypeError(f"Unsupported fixture spec type: {type(fixture).__name__}")


def materialize_skills(skills: Any, skills_dir: Path) -> None:
    """Write `<skills_dir>/<skill_name>/SKILL.md` files for `--skill-dir`."""
    if not skills or not isinstance(skills, dict):
        return
    for skill_name, md_content in skills.items():
        skill_path = skills_dir / skill_name / "SKILL.md"
        skill_path.parent.mkdir(parents=True, exist_ok=True)
        with open(skill_path, "wb") as f:
            f.write(str(md_content).encode("utf-8"))


def snapshot_workspace_files(workspace_dir: Path, explicit_paths: list[str] | None = None) -> dict[str, dict[str, Any]]:
    """Snapshot requested files plus all regular files in `workspace_dir` (excluding `.pi` / `__pycache__`)."""
    snapshots: dict[str, dict[str, Any]] = {}
    ignored_dirs = {".pi", "__pycache__", ".git"}

    rel_paths: set[str] = set()
    for root, dirs, files in os.walk(workspace_dir):
        dirs[:] = [d for d in dirs if d not in ignored_dirs]
        for fname in files:
            full = Path(root) / fname
            rel = full.relative_to(workspace_dir).as_posix()
            rel_paths.add(rel)

    if explicit_paths:
        for p in explicit_paths:
            rel_paths.add(p.replace("\\", "/"))

    for rel in sorted(rel_paths):
        full = workspace_dir / Path(rel)
        if not full.exists():
            snapshots[rel] = {
                "exists": False,
                "text": "",
                "size": 0,
                "has_crlf": False,
                "has_bare_lf": False,
            }
            continue

        raw = full.read_bytes()
        # Avoid bloating JSON output with multi-hundred-KB filler fixtures unless explicitly requested
        if len(raw) > 32768 and (not explicit_paths or rel not in [p.replace("\\", "/") for p in explicit_paths]):
            snapshots[rel] = {
                "exists": True,
                "text": f"<omitted {len(raw)} bytes>",
                "size": len(raw),
                "has_crlf": b"\r\n" in raw,
                "has_bare_lf": b"\n" in raw.replace(b"\r\n", b""),
            }
            continue

        text = raw.decode("utf-8", errors="replace")
        has_crlf = b"\r\n" in raw
        has_bare_lf = b"\n" in raw.replace(b"\r\n", b"")
        snapshots[rel] = {
            "exists": True,
            "text": text,
            "size": len(raw),
            "has_crlf": has_crlf,
            "has_bare_lf": has_bare_lf,
        }

    return snapshots
