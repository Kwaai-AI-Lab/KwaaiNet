#!/usr/bin/env python3
"""Calibrate card-vs-nugget support scoring for graph-only measures (DreamRAG-Forgetting-plan.md).

The eval2 NLI model marks short, unrelated entity cards as entailing gold nuggets (11 of 12 covered
nuggets inspected in the Manhattan smoke run were false positives). Before graph coverage and
retrieval relevance can be measured on cards, a scorer has to be chosen against labelled pairs.

    .venv/bin/python calib/card_support.py sample  --snapshots DIR [--n 150]
    .venv/bin/python calib/card_support.py label                       # Claude labels (public KB only)
    .venv/bin/python calib/card_support.py evaluate                    # precision/recall per candidate

Sampling is stratified by the current NLI score, so hard cases are represented:
  hi   NLI >= 0.9           what the metric counts today, with high confidence
  mid  0.5 <= NLI < 0.9     what the metric counts today, borderline
  near NLI < 0.5, the nugget's top-3 cards by cosine   plausible misses
  rand NLI < 0.5, any shortlisted card                 background
  prompt  NLI >= 0.5 for an in-prompt card of a graph-only eval (outside the 30 nearest cards):
          what retrieval relevance counts, where the inspected false positives came from
Each stratum's population size is kept, so precision and recall are reweighted to the population
rather than reported on the oversampled sample.

Candidates scored in `evaluate`: NLI at several thresholds, NLI behind a lexical-overlap gate,
and llama3.1:8b on the local Ollama as a judge (the only judge D6 can use). Claude provides the
labels and is not itself a candidate, since D6 text may not reach it.
"""
from __future__ import annotations

import argparse
import json
import random
import re
import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from common import WORK, read_jsonl  # noqa: E402
from corpus import clean_text  # noqa: E402
from metrics import load_gold  # noqa: E402

KB = "Manhattan"  # public: Claude may see its text
OUT = WORK / "calib"
SAMPLE, LABELS, REPORT = OUT / "card_pairs.jsonl", OUT / "card_labels.jsonl", OUT / "card_report.json"
STRATA = {"hi": 0.15, "mid": 0.15, "prompt": 0.35, "near": 0.2, "rand": 0.15}
SEED = 20261020
OLLAMA = "http://localhost:11434/api/chat"
JUDGE_MODEL = "llama3.1:8b"

RUBRIC = """You judge whether a short knowledge-graph entity card supports a factual claim.

Answer "supported" only if the card, read on its own, states the claim or directly implies it: a
reader with no other knowledge could confirm the claim from the card's text. Names, dates, numbers
and the relationship asserted must all be present or directly implied.
Answer "partial" if the card supports some but not all of the claim's content.
Answer "not_supported" otherwise, including when the card is merely on a related topic, mentions the
same entity without the claimed fact, or the claim is true but not stated on the card.
Do not use outside knowledge."""

SCHEMA = {"type": "object", "additionalProperties": False,
          "properties": {"label": {"type": "string", "enum": ["supported", "partial", "not_supported"]},
                         "reason": {"type": "string"}},
          "required": ["label", "reason"]}

LLAMA_SCHEMA = {"type": "object", "additionalProperties": False,
                "properties": {"label": SCHEMA["properties"]["label"]}, "required": ["label"]}

_STOP = set("the a an of and or to in on at for by with from as is was were be been are that this these those "
            "it its into than then which who whom whose what when where why how not no but also about after "
            "before over under between during their there they them his her he she we our you your".split())


def content_tokens(text: str) -> set[str]:
    return {t for t in re.findall(r"[a-z0-9]+", text.lower()) if len(t) >= 4 and t not in _STOP}


def user_prompt(card: str, nugget: str) -> str:
    return f"CARD:\n{card}\n\nCLAIM:\n{nugget}\n\nDoes the card support the claim?"


# -- sample --------------------------------------------------------------------------------------
def sample(snap_dir: Path, n: int, dumps: Path | None = None) -> dict:
    from graph_coverage import Embedder
    from nli.scorer import Scorer

    import numpy as np

    gold = load_gold(KB)
    nuggets = [(f"{q}#{i}", nu["text"]) for q, ns in sorted(gold.items()) for i, nu in enumerate(ns)]
    cards: dict[str, str] = {}
    for f in sorted(snap_dir.glob("*.cards.jsonl")):
        for c in read_jsonl(f):
            t = clean_text(c["card"])
            cards.setdefault(t, t)
    card_list = list(cards)
    emb = Embedder()
    ce, ne = emb(card_list), emb([t for _, t in nuggets])
    sims = ne @ ce.T
    scorer = Scorer()
    pools: dict[str, list[dict]] = {k: [] for k in STRATA}  # "prompt" filled from the dumps below
    for i, (nid, text) in enumerate(nuggets):
        top = np.argsort(-sims[i])[:30].tolist()  # the same neighbourhood graph_coverage shortlists
        scores = scorer.score_pairs([(card_list[j], text) for j in top])
        for rank, (j, s) in enumerate(zip(top, scores)):
            pair = {"nid": nid, "nugget": text, "card": card_list[j], "nli": round(s.entail, 4),
                    "cos": round(float(sims[i, j]), 4), "cos_rank": rank}
            if s.entail >= 0.9:
                pools["hi"].append(pair)
            elif s.entail >= 0.5:
                pools["mid"].append(pair)
            elif rank < 3:
                pools["near"].append(pair)
            else:
                pools["rand"].append(pair)
    if dumps:
        seen = {(p["nid"], p["card"]) for v in pools.values() for p in v}
        by_q: dict[str, list[tuple[str, str]]] = {}
        for nid, text in nuggets:
            by_q.setdefault(nid.split("#")[0], []).append((nid, text))
        prompt_pairs = {}
        for f in sorted(dumps.glob("*.jsonl")):
            for rec in read_jsonl(f):
                prem = {clean_text(c["context_text"]) for c in rec["retrieved"] if c["in_prompt"]}
                for nid, text in by_q.get(rec["qid"], []):
                    for card in prem:
                        if (nid, card) not in seen:
                            prompt_pairs[(nid, card)] = text
        keys = list(prompt_pairs)
        scores = scorer.score_pairs([(card, prompt_pairs[(nid, card)]) for nid, card in keys])
        for (nid, card), sc in zip(keys, scores):
            if sc.entail >= 0.5:
                pools["prompt"].append({"nid": nid, "nugget": prompt_pairs[(nid, card)], "card": card,
                                        "nli": round(sc.entail, 4), "cos": None, "cos_rank": None})
    rng = random.Random(SEED)
    OUT.mkdir(parents=True, exist_ok=True)
    picked = []
    for k, frac in STRATA.items():
        take = rng.sample(pools[k], min(len(pools[k]), round(n * frac)))
        for p in take:
            picked.append({**p, "stratum": k, "stratum_pop": len(pools[k])})
    rng.shuffle(picked)
    SAMPLE.write_text("".join(json.dumps(p) + "\n" for p in picked))
    return {k: {"population": len(v), "sampled": sum(p["stratum"] == k for p in picked)} for k, v in pools.items()}


# -- label ---------------------------------------------------------------------------------------
def label() -> dict:
    import claude

    done = {(r["nid"], r["card"]) for r in read_jsonl(LABELS)} if LABELS.exists() else set()
    n = 0
    with LABELS.open("a") as f:
        for p in read_jsonl(SAMPLE):
            if (p["nid"], p["card"]) in done:
                continue
            res = claude.call_json(kb=KB, kind="card_support_label", system=RUBRIC,
                                   user=user_prompt(p["card"], p["nugget"]), schema=SCHEMA,
                                   effort="low", max_tokens=1000)
            f.write(json.dumps({**p, "label": res["label"], "reason": res["reason"]}) + "\n")
            f.flush()
            n += 1
    return {"labelled": n, "total": len(read_jsonl(LABELS))}


# -- candidates ----------------------------------------------------------------------------------
def llama_judge(card: str, nugget: str, cache: dict) -> bool:
    key = json.dumps([card, nugget])
    if key not in cache:
        # Label only, and a hard token cap: with the free-text `reason` field the 8B model can
        # generate without end inside the JSON grammar, which stalled calibration on one pair.
        body = json.dumps({"model": JUDGE_MODEL, "stream": False, "format": LLAMA_SCHEMA,
                           "options": {"temperature": 0, "num_ctx": 4096, "num_predict": 32},
                           "messages": [{"role": "system", "content": RUBRIC},
                                        {"role": "user", "content": user_prompt(card, nugget)}]}).encode()
        req = urllib.request.Request(OLLAMA, body, {"Content-Type": "application/json"})
        for attempt in (1, 2):  # one retry: a stall under memory pressure, not a bad request
            try:
                with urllib.request.urlopen(req, timeout=300) as r:
                    cache[key] = json.loads(json.loads(r.read())["message"]["content"])["label"]
                break
            except TimeoutError:
                if attempt == 2:
                    raise
        (OUT / "llama_judge_cache.json").write_text(json.dumps(cache))  # survive a later failure
    return cache[key] == "supported"


def lexical_ok(card: str, nugget: str, frac: float) -> bool:
    nt = content_tokens(nugget)
    return bool(nt) and len(nt & content_tokens(card)) / len(nt) >= frac


def evaluate() -> dict:
    rows = read_jsonl(LABELS)
    cache_path = OUT / "llama_judge_cache.json"
    cache = json.loads(cache_path.read_text()) if cache_path.exists() else {}
    cands = {f"nli>={t}": (lambda r, t=t: r["nli"] >= t) for t in (0.5, 0.7, 0.9, 0.97)}
    for frac in (0.3, 0.5):
        for t in (0.5, 0.9):
            cands[f"nli>={t}+lex{frac}"] = lambda r, t=t, frac=frac: r["nli"] >= t and lexical_ok(r["card"], r["nugget"], frac)
    cands["llama_judge"] = lambda r: llama_judge(r["card"], r["nugget"], cache)
    cands["nli>=0.5+llama"] = lambda r: r["nli"] >= 0.5 and llama_judge(r["card"], r["nugget"], cache)
    # Population weights: each sampled pair stands for stratum_pop / sampled pairs of its stratum.
    sampled = {}
    for r in rows:
        sampled[r["stratum"]] = sampled.get(r["stratum"], 0) + 1
    w = {r["stratum"]: r["stratum_pop"] / sampled[r["stratum"]] for r in rows}
    gold_pos = [r["label"] == "supported" for r in rows]
    out = {"n": len(rows), "labels": {k: sum(r["label"] == k for r in rows)
                                      for k in ("supported", "partial", "not_supported")},
           "by_stratum": {s: {"n": sampled[s], "supported": sum(r["label"] == "supported" for r in rows
                                                                 if r["stratum"] == s)} for s in sampled},
           "candidates": {}}
    for name, fn in cands.items():
        pred = [fn(r) for r in rows]
        tp = sum(w[r["stratum"]] for r, p, g in zip(rows, pred, gold_pos) if p and g)
        fp = sum(w[r["stratum"]] for r, p, g in zip(rows, pred, gold_pos) if p and not g)
        fn_ = sum(w[r["stratum"]] for r, p, g in zip(rows, pred, gold_pos) if not p and g)
        prec = tp / (tp + fp) if tp + fp else None
        rec = tp / (tp + fn_) if tp + fn_ else None
        f1 = 2 * prec * rec / (prec + rec) if prec and rec else None
        out["candidates"][name] = {"precision": prec and round(prec, 3), "recall": rec and round(rec, 3),
                                   "f1": f1 and round(f1, 3), "predicted_pos_in_sample": sum(pred)}
    cache_path.write_text(json.dumps(cache))
    REPORT.write_text(json.dumps(out, indent=1))
    return out


def main(argv: list[str]) -> None:
    ap = argparse.ArgumentParser(description="card-support scorer calibration")
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("sample")
    s.add_argument("--snapshots", type=Path, required=True)
    s.add_argument("--n", type=int, default=150)
    s.add_argument("--dumps", type=Path, help="graph-only eval dumps, for the in-prompt stratum")
    sub.add_parser("label")
    sub.add_parser("evaluate")
    a = ap.parse_args(argv)
    res = sample(a.snapshots, a.n, a.dumps) if a.cmd == "sample" else label() if a.cmd == "label" else evaluate()
    print(json.dumps(res, indent=1))


if __name__ == "__main__":
    main(sys.argv[1:])
