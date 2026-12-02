"""Read text files agents leave on disk, including Codex's zstd-compressed rollouts."""

from __future__ import annotations

import io
from pathlib import Path


def read_utf8(path: Path) -> str:
    """UTF-8 text for `path`, decompressing a trailing `.zst` when present."""
    data = path.read_bytes()
    if path.name.endswith(".zst"):
        data = decompress_zstd(data)
    return data.decode("utf-8", errors="replace")


def decompress_zstd(data: bytes) -> bytes:
    try:
        import zstandard
    except ImportError as exc:
        raise OSError(
            "compressed Codex session (.jsonl.zst) needs the zstandard package; "
            "re-run the Cadri install or `uv sync` in the plugin"
        ) from exc
    reader = zstandard.ZstdDecompressor().stream_reader(io.BytesIO(data))
    try:
        return reader.read()
    finally:
        reader.close()
