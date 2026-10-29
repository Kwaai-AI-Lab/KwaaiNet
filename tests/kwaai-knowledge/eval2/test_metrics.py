"""Regression tests for eval2/metrics.py and the D6 analysis helpers.

Run with the eval2 venv: .venv/bin/python tests/kwaai-knowledge/eval2/test_metrics.py
"""
from __future__ import annotations

import sys
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE / "pilot"))
from d6_noseed_analyze import average_ranks, spearman  # noqa: E402
from metrics import question_metrics  # noqa: E402


class NoEntailment:
    def score_pairs(self, pairs):
        return [SimpleNamespace(entail=0.0, contradict=0.0) for _ in pairs]


def _rec(n_retrieved: int) -> dict:
    return {"run_tag": "t", "kb": "Legal", "qid": "q1", "answer": "", "graph_entities": 0,
            "graph_relations": 0, "keyword_hits": 0, "total_keywords": 0,
            "retrieved": [{"chunk_id": i, "text_hash": f"h{i}", "in_prompt": False,
                           "prompt_slot": None, "context_text": ""} for i in range(n_retrieved)]}


def _nugget(gold_chunk: int) -> dict:
    return {"text": "a fact", "gold_passages": [{"chunk_id": gold_chunk, "text_hash": f"h{gold_chunk}"}]}


def test_gold_passage_recall20_counts_only_the_top_20() -> None:
    # Regression (review of #239): the hit set was built from every retrieved chunk, so a
    # run with -k above 20 credited gold passages ranked 21st or lower.
    row = question_metrics(_rec(25), [_nugget(21)], NoEntailment(), None)
    assert row["gold_passage_recall20"] == 0.0, row["gold_passage_recall20"]
    row = question_metrics(_rec(25), [_nugget(2)], NoEntailment(), None)
    assert row["gold_passage_recall20"] == 1.0, row["gold_passage_recall20"]


def test_average_ranks_share_ties() -> None:
    assert average_ranks([50, 60, 60, 60, 70]) == [0.0, 2.0, 2.0, 2.0, 4.0]


def test_spearman_matches_scipy_with_ties() -> None:
    # Regression (review of #239): ties took the last rank of their run, not the mean.
    # Expected values are scipy.stats.spearmanr's.
    assert spearman([1, 2, 3, 4, 5], [50, 60, 60, 60, 70]) == 0.894
    assert spearman([1, 2, 3, 4, 5, 6], [3, 3, 1, 2, 2, 5]) == 0.088
    assert spearman([1, 2, 3, 4], [4, 3, 2, 1]) == -1.0



def test_base_kb_maps_forgetting_clones_to_their_source() -> None:
    from metrics import base_kb

    assert [base_kb(k) for k in ("Manhattan_df", "Manhattan_dfR2", "D6_dfE")] == ["Manhattan", "Manhattan", "D6"]
    assert [base_kb(k) for k in ("D6_s10E", "Legal_e2B")] == ["D6_s10", "Legal"]  # unchanged


def test_base_kb_maps_capture_checked_clones_to_their_slice_gold() -> None:
    """Regression: the capture runs' clones carry a C (NIST_df10C, NIST_df10CF), which base_kb did
    not strip, so the NIST capture run failed at score with "no verified gold for NIST_df10C"."""
    from metrics import base_kb

    assert [base_kb(k) for k in ("NIST_df10C", "NIST_df10CF", "Legal_df10CR2", "Legal_df100CE")] == [
        "NIST_p10", "NIST_p10", "Legal_p10", "Legal"]
    assert [base_kb(k) for k in ("NIST_df10", "NIST_df1R2")] == ["NIST_p10", "NIST_p1"]


def test_base_kb_maps_pair_mark_clones_to_their_slice_gold() -> None:
    """The per-(chunk, entity) runs' clones carry a P after the optional C (NIST_df10PF)."""
    from metrics import base_kb

    assert [base_kb(k) for k in ("NIST_df10P", "NIST_df10PF", "Legal_df10PR2", "Legal_df10CPF")] == [
        "NIST_p10", "NIST_p10", "Legal_p10", "Legal_p10"]


def test_dream_forget_analysis_end_to_end_on_synthetic_runs() -> None:
    """Synthetic R/F/R2 runs where recall rises with graph coverage and F equals R: H1 slopes are
    positive, the forget term sits at zero, and the plot renders a panel with the y = x ceiling."""
    import json
    import random
    import tempfile

    import dream_forget_analyze as dfa

    rng = random.Random(1)
    with tempfile.TemporaryDirectory() as tmp:
        dfa.ROOT = Path(tmp)
        d = dfa.ROOT / "Toy"
        (d / "snapshots").mkdir(parents=True)
        cov, met = [], []
        snaps = [("0", 0, 1), ("0", 0, 2), ("E0", 0, 1), ("E0", 0, 2)] + [(a, c, 1) for a in ("R", "F", "R2") for c in range(1, 6)]
        for arm, c, rep in snaps:
            x = 0.1 + 0.08 * c
            snap = dfa.snapshot_name(arm, c)
            if rep == 1:
                cov.append({"snapshot": snap, "coverage": x, "by_question": {f"q{q}": x for q in range(12)}})
                if c and arm != "E0":
                    (d / "snapshots" / f"{snap}.dream.json").write_text(
                        json.dumps({"chunks_processed_total": 10 * c, "chunks_total": 100}))
            for q in range(12):
                base = 0.05 * (q % 4) if arm != "E0" else 0.02
                met.append({"run_tag": f"Toy_df:{arm}:c{c:02d}:r{rep}:graph-only", "qid": f"q{q}",
                            "coverage": min(1, base + 0.8 * x + rng.gauss(0, 0.01)),
                            "answer_recall": min(1, base + 0.5 * x + rng.gauss(0, 0.01))})
        (d / "graph_coverage.jsonl").write_text("".join(json.dumps(r) + "\n" for r in cov))
        (d / "metrics.jsonl").write_text("".join(json.dumps(r) + "\n" for r in met))
        res = dfa.analyse("Toy")
        assert [p["cycle"] for p in res["curves"]["F"]] == [0, 1, 2, 3, 4, 5]
        assert res["curves"]["F"][2]["processed_frac"] == 0.2
        # The empty-graph floor is a reference line, never a curve point.
        assert res["recall_floor"] is not None and res["recall_floor"] < 0.1
        assert all(p["cycle"] != 0 or p["x"] == 0.1 for p in res["curves"]["R"])
        for arm in ("R", "F"):
            assert res["h1"][arm]["recall"]["spearman"] > 0.9, res["h1"][arm]
            assert res["h1"][arm]["recall"]["mixedlm_slope"]["coef"] > 0.3
        assert res["h2"]["recall"]["equivalent_within_margin"], res["h2"]["recall"]
        # Cycle 0 enters the pooled H2 model once, under R only.
        h2 = dfa.long_rows(dfa.load_kb("Toy"), ("R", "F"), c0_arms=("R",))
        c0 = [r for r in h2 if r["x"] == 0.1]
        assert len(c0) == 12 and {r["arm"] for r in c0} == {"R"}
        # x is the per-question mean, not the nugget-pooled share.
        assert dfa.graph_x({"coverage": 0.5, "by_question": {"a": 1.0, "b": 0.0, "c": 0.0}}) == 1 / 3
        page = dfa.write_html([res])
        assert "Toy" in page and 'class="ceiling"' in page and "empty graph" in page and page.count("<circle") == 2 * 6 * 2  # R and F, cycles 0-5, two measures



def test_floor_and_cycle0_evals_never_share_a_dump() -> None:
    # Regression: the tag derived arm "0" from cycle 0, so the empty-graph floor ("E0", cycle 0)
    # deleted and overwrote cycle 0's dump.
    from dream_forget import eval_tag

    assert eval_tag("Manhattan", "E0", 0, 1) != eval_tag("Manhattan", "0", 0, 1)
    assert eval_tag("Manhattan", "F", 3, 1) == "Manhattan_df:F:c03:r1:graph-only"


if __name__ == "__main__":
    for name, fn in list(globals().items()):
        if name.startswith("test_") and callable(fn):
            fn()
            print(f"ok  {name}")
