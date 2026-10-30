"""Tests for pilot/fact_audit.py.

Run with: .venv/bin/python -m pytest tests/kwaai-knowledge/eval2/test_fact_audit.py
"""
from __future__ import annotations

import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE / "pilot"))
from fact_audit import answer_matches, shares_run, summarise  # noqa: E402


def test_answer_matches_agrees_with_the_capture_check() -> None:
    """The cases of `capture::tests`: the lexical judge must be the capture check's rule."""
    assert answer_matches("Ada Lovelace", "It was Lady Ada Lovelace.")
    assert answer_matches("the Analytical Engine", "Babbage's engine")
    assert answer_matches("in 1843", "She published the notes in 1843")
    assert not answer_matches("in 1843", "She published the notes in 1842")
    assert not answer_matches("12 members", "a committee of members")
    assert not answer_matches("Charles Babbage", "Ada Lovelace")
    assert not answer_matches("Ada Lovelace", "")
    assert answer_matches("Yes", "yes, it was")
    assert not answer_matches("No", "yes")


def _v(chunk: int, held: bool, cause: str | None = None, relational=True, expressible=True, reached=True) -> dict:
    v = {"chunk_id": chunk, "relational": relational, "expressible": expressible, "reached": reached,
         "held": {"lexical": held, "nli+lex": held, "nli": True}, "on_named": held and chunk == 1,
         "verbatim": held}
    if cause:
        v["cause"] = cause
    if not v["on_named"]:
        v["cause_named"] = cause or "d"
    return v


def test_summary_counts_chunks_by_held_share_and_misses_by_cause() -> None:
    rows = [{"chunk_id": 1, "facts": [{}] * 2}, {"chunk_id": 2, "facts": [{}] * 2},
            {"chunk_id": 3, "facts": []}]
    verdicts = [_v(1, True), _v(1, True),
                _v(2, True), _v(2, False, "a", expressible=False)]
    s = summarise("F_c16", rows, verdicts)
    lex = s["judges"]["lexical"]
    assert lex["held_share"] == 0.75
    assert lex["chunks_at"] == {"0.5": 2, "0.8": 1, "1.0": 1}
    assert lex["chunks_with_no_facts"] == 1
    assert s["causes"] == {"a": 1, "b": 0, "c": 0, "d": 0}
    assert s["not_on_named"] == 2 and s["causes_not_on_named"] == {"a": 1, "b": 0, "c": 0, "d": 1}
    assert s["lexical_held_on_named"] == 0.667 and s["held_on_named_share"] == 0.5
    assert s["crosstab"] == {"relational=True expressible=False reached=True": 1}


def test_a_verbatim_copy_needs_a_long_shared_run() -> None:
    chunk = "one two three four five six seven eight nine ten eleven twelve thirteen"
    assert shares_run("Card. one two three four five six seven eight nine ten eleven twelve", chunk)
    assert not shares_run("one two three four five six seven eight nine ten eleven", chunk)
