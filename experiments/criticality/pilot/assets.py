"""Pinned model assets. Only these files are downloaded; inference runs offline."""

from __future__ import annotations

import hashlib
import os
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class Pin:
    repo: str
    revision: str
    files: tuple[str, ...]
    sha256: dict[str, str]


UNIXCODER = Pin(
    repo="microsoft/unixcoder-base",
    revision="5604afdc964f6c53782a6813140ade5216b99006",
    files=(
        "config.json",
        "pytorch_model.bin",
        "vocab.json",
        "merges.txt",
        "tokenizer_config.json",
        "special_tokens_map.json",
    ),
    sha256={"pytorch_model.bin": "6732b60037b086557e4c731c3748c99b4fec735d9ffe3c4c70061fd142e6b9d9"},
)

# Same patterns `laya.load` uses. The repo also ships Python files; they are never fetched.
LAYA = Pin(
    repo="convaiinnovations/laya",
    revision="55cf4c4ebb4ebe31b2550e8bdf3bd21b99753851",
    files=("rl_agent_config.json", "model.safetensors", "tokenizer/*", "encoder/*"),
    # Observed at first download (equals the Hugging Face LFS object id).
    sha256={"model.safetensors": "891102d372688fc2a094dac56a384bc537b87c63f21f9f3dac0be2b7cbc8d86c"},
)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def local_dir(pin: Pin, download: bool = False) -> Path:
    """Snapshot directory of a pin. Without `download`, it reads the local cache only."""
    from huggingface_hub import snapshot_download

    path = Path(
        snapshot_download(
            pin.repo,
            revision=pin.revision,
            allow_patterns=list(pin.files),
            local_files_only=not download,
        )
    )
    for name, expected in pin.sha256.items():
        actual = sha256_file(path / name)
        if actual != expected:
            raise RuntimeError(f"{pin.repo}/{name}: sha256 {actual} != pinned {expected}")
    if any(p.suffix == ".py" for p in path.rglob("*")):
        raise RuntimeError(f"{pin.repo}: snapshot holds Python files; refusing remote code")
    return path


def fetch() -> None:
    for pin in (UNIXCODER, LAYA):
        print(f"{pin.repo}@{pin.revision}: {local_dir(pin, download=True)}")


def go_offline() -> None:
    os.environ["HF_HUB_OFFLINE"] = "1"
    os.environ["TRANSFORMERS_OFFLINE"] = "1"
    os.environ.setdefault("USE_TF", "0")
