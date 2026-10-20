#!/usr/bin/env python3
"""Graph completion as gold-fact coverage: the share of reachable gold nuggets that some entity card
in the graph entails. Query-independent, so it measures what long-term memory holds rather than what
retrieval happens to surface. Plan: projects/kwaai-knowledge/plans/DreamRAG-Forgetting-plan.md.

    kwaainet rag graph cards --kb KB > cards.jsonl
    .venv/bin/python graph_coverage.py --kb KB --cards cards.jsonl --out coverage.json [--audit 40]

Cards are the exact text graph-only retrieval shows the model (`retriever::graph_only_cards`), and
are cleaned and scored exactly as metrics.py scores in-prompt passages (same NLI model, same THETA,
same cache). Retrieval coverage over those cards can therefore never exceed this number.

Scoring every nugget against every card is ~10^5-10^6 NLI pairs per snapshot, so each nugget is
scored against a shortlist: the union of its BM25 top-k and embedding top-k cards. `--audit N`
scores N random nuggets against every card and reports how many entailed nuggets the shortlist
missed; the shortlist is only trustworthy while that stays near zero.
"""
from __future__ import annotations

import argparse
import json
import random
import re
import sqlite3
import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from common import WORK, read_jsonl, text_hash  # noqa: E402
from corpus import clean_text  # noqa: E402
from metrics import THETA, base_kb, load_gold  # noqa: E402

EMBED_URL = "http://localhost:11434/api/embed"
EMBED_MODEL = "nomic-embed-text"
_TOKEN = re.compile(r"[a-z0-9]+")


def tokens(text: str) -> list[str]:
    return _TOKEN.findall(text.lower())


class Embedder:
    """Ollama embeddings, cached by text hash: most cards do not change between snapshots."""

    def __init__(self, cache_path: Path | None = None):
        cache_path = cache_path or (WORK / "cache" / "embed.sqlite")
        cache_path.parent.mkdir(parents=True, exist_ok=True)
        self.db = sqlite3.connect(cache_path)
        self.db.execute("CREATE TABLE IF NOT EXISTS emb (h TEXT, model TEXT, v TEXT, PRIMARY KEY (h, model))")

    def __call__(self, texts: list[str], batch: int = 64):
        import numpy as np

        out: list = [None] * len(texts)
        todo = []
        for i, t in enumerate(texts):
            row = self.db.execute("SELECT v FROM emb WHERE h=? AND model=?", (text_hash(t), EMBED_MODEL)).fetchone()
            if row:
                out[i] = json.loads(row[0])
            else:
                todo.append(i)
        for s in range(0, len(todo), batch):
            idx = todo[s:s + batch]
            body = json.dumps({"model": EMBED_MODEL, "input": [texts[i] for i in idx]}).encode()
            req = urllib.request.Request(EMBED_URL, body, {"Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=300) as r:
                embs = json.loads(r.read())["embeddings"]
            if len(embs) != len(idx):
                raise RuntimeError(f"embed returned {len(embs)} vectors for {len(idx)} inputs")
            for i, e in zip(idx, embs):
                out[i] = e
                self.db.execute("INSERT OR REPLACE INTO emb VALUES (?,?,?)",
                                (text_hash(texts[i]), EMBED_MODEL, json.dumps(e)))
            self.db.commit()
        m = np.asarray(out, dtype="float32")
        return m / np.maximum(np.linalg.norm(m, axis=1, keepdims=True), 1e-9)


def shortlist(nuggets: list[str], cards: list[str], k: int, embed: Embedder) -> list[list[int]]:
    """Per nugget: indices of its BM25 top-k ∪ embedding top-k cards."""
    import numpy as np
    from rank_bm25 import BM25Okapi

    bm25 = BM25Okapi([tokens(c) or ["_"] for c in cards])
    ce, ne = embed(cards), embed(nuggets)
    sims = ne @ ce.T
    out = []
    for i, n in enumerate(nuggets):
        lex = np.argsort(-bm25.get_scores(tokens(n)))[:k]
        sem = np.argsort(-sims[i])[:k]
        out.append(sorted(set(lex.tolist()) | set(sem.tolist())))
    return out


def coverage(kb: str, cards_path: Path, k: int = 20, audit: int = 0, seed: int = 0, scorer=None) -> dict:
    from nli.scorer import Scorer

    scorer = scorer or Scorer()
    cards_raw = read_jsonl(cards_path)
    cards = [clean_text(c["card"]) for c in cards_raw]
    gold = load_gold(base_kb(kb))
    nuggets = [(qid, i, n) for qid, ns in sorted(gold.items()) for i, n in enumerate(ns)]
    texts = [n["text"] for _, _, n in nuggets]
    result = {"kb": kb, "cards": len(cards), "nuggets": len(nuggets), "theta": THETA, "k": k}
    if not cards or not nuggets:
        return {**result, "coverage": 0.0, "covered": [], "by_question": {}}

    lists = shortlist(texts, cards, k, Embedder())
    covered, best_card, by_q = [], {}, {}
    for (qid, i, n), idx in zip(nuggets, lists):
        s = scorer.score_pairs([(cards[j], n["text"]) for j in idx])
        j = max(range(len(s)), key=lambda x: s[x].entail)
        nid = n.get("id") or f"{qid}#{i}"
        hit = s[j].entail >= THETA
        by_q.setdefault(qid, [0, 0])
        by_q[qid][1] += 1
        if hit:
            covered.append(nid)
            best_card[nid] = cards_raw[idx[j]]["entity_id"]
            by_q[qid][0] += 1
    result.update(coverage=len(covered) / len(nuggets), covered=covered, best_card=best_card,
                  by_question={q: h / t for q, (h, t) in by_q.items()},
                  mean_shortlist=sum(map(len, lists)) / len(lists))

    if audit:
        rng = random.Random(seed)
        sample = rng.sample(range(len(nuggets)), min(audit, len(nuggets)))
        missed = []
        for x in sample:
            qid, i, n = nuggets[x]
            if (n.get("id") or f"{qid}#{i}") in best_card:
                continue
            s = scorer.score_pairs([(c, n["text"]) for c in cards])
            if max(v.entail for v in s) >= THETA:
                missed.append(n.get("id") or f"{qid}#{i}")
        result["audit"] = {"sampled": len(sample), "missed_by_shortlist": missed,
                           "miss_rate": len(missed) / len(sample)}
    return result


def main(argv: list[str]) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--kb", required=True, help="KB (or a clone of it) whose frozen gold scores the cards")
    ap.add_argument("--cards", type=Path, required=True, help="`rag graph cards` JSONL")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--k", type=int, default=20, help="per-retriever shortlist size (default 20)")
    ap.add_argument("--audit", type=int, default=0, help="score N random nuggets against every card")
    a = ap.parse_args(argv)
    res = coverage(a.kb, a.cards, a.k, a.audit)
    a.out.write_text(json.dumps(res, indent=1))
    print(json.dumps({k: v for k, v in res.items() if k not in ("covered", "best_card", "by_question")}))


if __name__ == "__main__":
    main(sys.argv[1:])
