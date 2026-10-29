"""Regression tests for eval2/driver/build.py.

Run with: python3 tests/kwaai-knowledge/eval2/test_build.py
"""
from __future__ import annotations

import multiprocessing as mp
import sqlite3
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE / "driver"))
import build  # noqa: E402
import common  # noqa: E402


def _clone_after(barrier, home: Path, name: str) -> None:
    common.KWAAINET_HOME = build.KWAAINET_HOME = home
    barrier.wait()
    build.clone("Src", name)


def test_concurrent_clones_keep_every_registration() -> None:
    """Regression: two drivers cloning at once each wrote config.yaml back with only their own
    registration, so one clone had data but no entry ("KB 'D6_df10PE' not initialised")."""
    home = Path(tempfile.mkdtemp())
    (home / "rag" / "Src").mkdir(parents=True)
    sqlite3.connect(home / "rag" / "Src" / "t1.db").close()
    (home / "config.yaml").write_text(
        f"rag_kbs:\n  Src:\n    tenant_id: t1\n    rag_data_dir: {home / 'rag' / 'Src'}\n")
    names = [f"C{i}" for i in range(8)]
    ctx = mp.get_context("fork")
    barrier = ctx.Barrier(len(names))
    procs = [ctx.Process(target=_clone_after, args=(barrier, home, n)) for n in names]
    for p in procs:
        p.start()
    for p in procs:
        p.join()
    cfg = (home / "config.yaml").read_text()
    assert [n for n in names if f"\n  {n}:\n" not in cfg] == []


if __name__ == "__main__":
    for _ in range(5):
        test_concurrent_clones_keep_every_registration()
    print("ok")
