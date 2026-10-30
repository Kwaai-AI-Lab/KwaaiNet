#!/usr/bin/env python3
"""Fact audit: what the graph holds of a chunk, and why it misses the rest (DreamRAG-Forgetting-plan.md,
amendment 9).

    .venv/bin/python pilot/fact_audit.py facts --kb NIST [--llm claude|ollama] [--n 100] [--seed 0]
    .venv/bin/python pilot/fact_audit.py score --kb NIST [--graphs c00,R_c16,F_c16]
    .venv/bin/python pilot/fact_audit.py check --kb NIST [--graph F_c16] [--n 30]

Reads a finished per-pair run (`results/dream_forget/<KB>_p10_b40000_pairs/`) and writes to its
`fact_audit/` directory. Nothing is dreamed and no KB is touched.

`facts` samples chunks linked to at least one entity and splits each into atomic facts, once, so
every graph is judged on the same facts. Each fact carries its subject, object and predicate phrase,
and the declared predicate of the KB's ontology that expresses it, or "none". The ontology's
fallback predicate is unset, so the build dropped every relation whose predicate fit none: a
relational fact marked "none" is one a closed predicate list cannot hold as an edge. The graph keeps
no record of those drops (no relation carries `original_predicate`), so the extractor's verdict is
the only measure of cause (a) available; amendment 9 planned to read it from the graph.

`score` judges each fact against the cards of one snapshot: the cards of the chunk's linked
entities, plus each fact's BM25 and embedding top-8 over every card (`graph_coverage.shortlist`,
standing in for graph-only retrieval). Three judges, the first the primary:
  lexical   `capture::answer_matches`: every number of the fact, and half its content words, in one card
  nli+lex   NLI entailment >= 0.9 and content-token overlap >= 0.3 on the same card (calib/card_support)
  nli       NLI entailment >= THETA, which over-accepts on cards; for comparison only
Two refinements of the primary judge, because dreaming copies chunk sentences into cards, often onto
an entity the sentence is not about (the smoke run found a technique's description on a
publication's card):
  on_named  held by the card of an entity the fact names, the card graph-only retrieval would show
  verbatim  the holding card shares a run of VERBATIM_RUN words with the chunk
Each fact the primary judge misses gets one cause, in this order:
  c  not reached: no entity the fact names (or, naming none, no entity of the chunk) has a
     (chunk, entity) mark, so dreaming never read the chunk for it
  a  predicate gap: relational, and no declared predicate expresses it
  b  not relational: the fact does not relate two named things
  d  other: relational, expressible, reached, and still not held
The full cross-tab of the three flags is reported too, so the order hides nothing. The same causes
are given for every fact not held on a named entity's card (`causes_not_on_named`).

`check` writes a sheet of random facts with their chunk, best card and verdicts, for a reader to
judge both the facts and the primary judge.
"""
from __future__ import annotations

import argparse
import json
import random
import re
import sqlite3
import statistics as st
import sys
import urllib.request
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from common import data_dir, read_jsonl, require_public, tenant_of, text_hash  # noqa: E402

RESULTS = HERE.parents[1] / "results" / "dream_forget"
PROMPT_VERSION = "fact-audit-v1"
MAX_FACTS = 12
SHORTLIST_K = 8
NLI_LEX = (0.9, 0.3)
THRESHOLDS = (0.5, 0.8, 1.0)
VERBATIM_RUN = 12
OLLAMA_URL = "http://localhost:11434/api/chat"
OLLAMA_MODEL = "llama3.1:8b"

SYSTEM = f"""You split a passage of a document into atomic facts, for testing whether a knowledge graph holds them.

A fact is ONE checkable claim the passage makes.

Rules:
- Each fact is a single declarative sentence that stands alone: name every person, organisation,
  document, system or thing in full. No "it", "this", "the framework" pointing outside the fact.
- One claim per fact. Split conjunctions of independent claims.
- Keep the numbers, dates, conditions and qualifiers the claim depends on.
- Use only what the passage states. Do not add, correct or infer.
- Skip headings, page furniture, citations and text that makes no claim.
- At most {MAX_FACTS} facts; keep the most informative.

For each fact also give:
- subject: the main named thing it is about, as written in the passage.
- object: the second named thing it relates the subject to, or "" if it relates the subject to
  no other named thing (a definition, a number, a requirement, a property).
- predicate: a short verb phrase for how subject relates to object, or "" when object is "".
- declared: the one predicate from the DECLARED list that expresses that relation, or "none" if
  none does; "n/a" when object is "". Choose a declared predicate only if it keeps the meaning;
  a loose fit is "none"."""


def schema(declared: list[str]) -> dict:
    return {
        "type": "object",
        "properties": {"facts": {"type": "array", "items": {
            "type": "object",
            "properties": {"text": {"type": "string"}, "subject": {"type": "string"},
                           "object": {"type": "string"}, "predicate": {"type": "string"},
                           "declared": {"type": "string", "enum": sorted(declared) + ["none", "n/a"]}},
            "required": ["text", "subject", "object", "predicate", "declared"],
            "additionalProperties": False}}},
        "required": ["facts"],
        "additionalProperties": False,
    }


# -- the run ---------------------------------------------------------------------------------------


def run_dir(kb: str) -> Path:
    d = RESULTS / f"{kb}_p10_b40000_pairs"
    if not (d / "slice_chunk_ids.txt").exists():
        raise SystemExit(f"no per-pair run at {d}")
    return d


def slice_ids(run: Path) -> list[int]:
    return [int(x) for line in (run / "slice_chunk_ids.txt").read_text().splitlines()
            if line.strip() and not line.startswith("#") for x in line.split()]


def chunk_texts(kb: str, ids: set[int]) -> dict[int, str]:
    db = data_dir(kb) / f"{tenant_of(kb)}.db"
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    out = {}
    for k, v in con.execute("SELECT key, value FROM chunks"):
        cid = int.from_bytes(bytes(k)[-8:], "little", signed=True)
        if cid in ids:
            out[cid] = json.loads(v)["text"]
    con.close()
    return out


class Graph:
    """One snapshot: live entities, chunk links, (chunk, entity) marks, cards, declared predicates."""

    def __init__(self, run: Path, name: str):
        self.name = name
        db = sqlite3.connect(f"file:{run / 'snapshots' / (name + '.db')}?mode=ro", uri=True)
        self.entities = {}
        for (v,) in db.execute("SELECT CAST(value AS TEXT) FROM entities"):
            e = json.loads(v)
            self.entities[e["id"]] = [e["name"], *(e.get("aliases") or [])]
        self.links: dict[int, list[int]] = {}
        for k, v in db.execute("SELECT key, value FROM chunk_entity"):
            if len(k) == 8:
                cid = int.from_bytes(bytes(k), "little", signed=True)
                self.links[cid] = [e for e in json.loads(v) if e in self.entities]
        self.marks: dict[int, set[int]] = defaultdict(set)
        if db.execute("SELECT 1 FROM sqlite_master WHERE name = 'chunk_entity_processed'").fetchone():
            for c, e in db.execute("SELECT chunk_id, entity_id FROM chunk_entity_processed"):
                self.marks[c].add(e)
        meta = {(k if isinstance(k, str) else bytes(k).decode()): v
                for k, v in db.execute("SELECT key, value FROM metadata")}
        ont = json.loads(meta["kb_ontology"]) if "kb_ontology" in meta else {}
        self.declared = sorted({n for r in ont.get("relation_types", [])
                                for n in (r["name"], r.get("inverse")) if n})
        db.close()
        cards = read_jsonl(run / "snapshots" / f"{name}.cards.jsonl")
        self.card_text = [c["card"] for c in cards]
        self.card_of = {c["entity_id"]: i for i, c in enumerate(cards)}

    def named(self, chunk: int, mention: str) -> list[int]:
        """Linked entities of the chunk whose name or alias matches `mention`."""
        m = norm(mention)
        if len(m) < 3:
            return []
        return [e for e in self.links.get(chunk, [])
                if any((n := norm(x)) and (n == m or (min(len(n), len(m)) >= 4 and (n in m or m in n)))
                       for x in self.entities[e])]


def norm(s: str) -> str:
    return " ".join(re.findall(r"[a-z0-9]+", s.lower()))


# -- judges ----------------------------------------------------------------------------------------

# `capture::STOPWORDS`, kept identical so `lexical` is the capture check's rule.
STOPWORDS = set("the and for with that this from was were are his her its their has had have not but which "
                "who whom into onto upon about after before also than then there they them she him our out "
                "all any can may per".split())


def _tokens(s: str) -> list[str]:
    return [t for t in re.split(r"[\W_]+", s.lower()) if t]  # Rust: split on !is_alphanumeric


def answer_matches(reference: str, candidate: str) -> bool:
    """Port of `capture::answer_matches`: every number of the reference, and half its other content
    words, appear in the candidate."""
    cand = set(_tokens(candidate))
    if not cand:
        return False
    ref = _tokens(reference)
    keep = [t for t in ref if any(c.isdigit() for c in t) or (len(t) >= 3 and t not in STOPWORDS)]
    numbers = [t for t in keep if any(c.isdigit() for c in t)]
    words = [t for t in keep if not any(c.isdigit() for c in t)]
    if not numbers and not words:
        return bool(ref) and all(t in cand for t in ref)
    if not all(t in cand for t in numbers):
        return False
    return 2 * sum(t in cand for t in words) >= len(words)


def shares_run(a: str, b: str, n: int = VERBATIM_RUN) -> bool:
    """Whether `a` and `b` share a run of n consecutive words."""
    ta, tb = _tokens(a), _tokens(b)
    grams = {tuple(ta[i:i + n]) for i in range(len(ta) - n + 1)}
    return any(tuple(tb[i:i + n]) in grams for i in range(len(tb) - n + 1))


def lex_overlap(card: str, fact: str) -> float:
    from calib.card_support import content_tokens

    ft = content_tokens(fact)
    return len(ft & content_tokens(card)) / len(ft) if ft else 0.0


# -- facts -----------------------------------------------------------------------------------------


def extract(kb: str, llm: str, text: str, declared: list[str], url: str) -> list[dict]:
    user = f"DECLARED predicates: {', '.join(declared) or '(none)'}\n\nPASSAGE:\n{text}"
    sch = schema(declared)
    if llm == "claude":
        from claude import call_json

        out = call_json(kb=kb, kind="fact_audit", system=SYSTEM, user=user, schema=sch, effort="low")
    else:
        body = json.dumps({"model": OLLAMA_MODEL, "stream": False, "format": sch,
                           "options": {"temperature": 0, "num_ctx": 8192},
                           "messages": [{"role": "system", "content": SYSTEM},
                                        {"role": "user", "content": user}]}).encode()
        req = urllib.request.Request(url, body, {"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=600) as r:
            out = json.loads(json.loads(r.read())["message"]["content"])
    # A small model can repeat one sentence many times (llama3.1:8b did, with different subjects).
    seen, facts = set(), []
    for f in out["facts"]:
        key = norm(f["text"])
        if key and key not in seen:
            seen.add(key)
            facts.append(f)
    facts = facts[:MAX_FACTS]
    for f in facts:  # the schema cannot tie "declared" to "object"; make them agree
        if not f["object"].strip():
            f["object"] = f["predicate"] = ""
            f["declared"] = "n/a"
        elif f["declared"] == "n/a":
            f["declared"] = "none"
    return facts


def do_facts(a) -> None:
    run = run_dir(a.kb)
    if a.llm == "claude":
        require_public(a.kb)
    out_dir = run / "fact_audit"
    out_dir.mkdir(exist_ok=True)
    c0 = Graph(run, "c00")
    linked = sorted(c for c in slice_ids(run) if c0.links.get(c))
    sample = sorted(random.Random(a.seed).sample(linked, min(a.n, len(linked))))
    texts = chunk_texts(a.kb, set(sample))
    path = out_dir / "facts.jsonl"
    done = {r["chunk_id"] for r in read_jsonl(path)} if path.exists() else set()
    with path.open("a") as f:
        for i, cid in enumerate(sample):
            if cid in done:
                continue
            facts = extract(a.kb, a.llm, texts[cid], c0.declared, a.ollama_url)
            f.write(json.dumps({"chunk_id": cid, "text_hash": text_hash(texts[cid]), "llm": a.llm,
                                "prompt": PROMPT_VERSION, "facts": facts}) + "\n")
            f.flush()
            print(f"[{i + 1}/{len(sample)}] chunk {cid}: {len(facts)} facts", flush=True)
    (out_dir / "sample.json").write_text(json.dumps(
        {"kb": a.kb, "seed": a.seed, "n": len(sample), "linked_in_slice": len(linked), "chunks": sample}, indent=1))


# -- score -----------------------------------------------------------------------------------------


def score_graph(run: Path, name: str, rows: list[dict], texts: dict[int, str], scorer,
                embed) -> tuple[dict, list[dict]]:
    from graph_coverage import shortlist
    from metrics import THETA

    g = Graph(run, name)
    flat = [(r["chunk_id"], f) for r in rows for f in r["facts"]]
    lists = shortlist([f["text"] for _, f in flat], g.card_text, SHORTLIST_K, embed) if g.card_text else [[] for _ in flat]
    verdicts = []
    for (cid, f), near in zip(flat, lists):
        idx = sorted({g.card_of[e] for e in g.links.get(cid, []) if e in g.card_of} | set(near))
        cards = [g.card_text[i] for i in idx]
        names = {e for m in (f["subject"], f["object"]) if m for e in g.named(cid, m)}
        named_cards = {g.card_of[e] for e in names if e in g.card_of}
        nli = scorer.score_pairs([(c, f["text"]) for c in cards]) if cards else []
        ent = [s.entail for s in nli]
        lex_hit = [j for j, c in enumerate(cards) if answer_matches(f["text"], c)]
        gated = [j for j, c in enumerate(cards) if ent[j] >= NLI_LEX[0] and lex_overlap(c, f["text"]) >= NLI_LEX[1]]
        best = lex_hit[0] if lex_hit else (max(range(len(cards)), key=lambda j: ent[j]) if cards else None)
        about = names or set(g.links.get(cid, []))
        relational = bool(f["object"])
        v = {"chunk_id": cid, "fact": f["text"], "relational": relational,
             "expressible": f["declared"] not in ("none", "n/a"), "declared": f["declared"],
             "predicate": f["predicate"], "named_entities": len(names),
             "reached": bool(about & g.marks.get(cid, set())),
             "held": {"lexical": bool(lex_hit), "nli+lex": bool(gated), "nli": bool(ent) and max(ent) >= THETA},
             "on_named": any(idx[j] in named_cards for j in lex_hit),
             "verbatim": any(shares_run(cards[j], texts[cid]) for j in lex_hit),
             "candidates": len(cards), "best_card": cards[best][:400] if best is not None else None}
        cause = ("c" if not v["reached"] else "a" if relational and not v["expressible"]
                 else "b" if not relational else "d")
        if not v["held"]["lexical"]:
            v["cause"] = cause
        if not v["on_named"]:
            v["cause_named"] = cause
        verdicts.append(v)
    return summarise(name, rows, verdicts), verdicts


def summarise(name: str, rows: list[dict], verdicts: list[dict]) -> dict:
    per_chunk = Counter(v["chunk_id"] for v in verdicts)
    n_facts = [len(r["facts"]) for r in rows]
    out = {"graph": name, "chunks": len(rows), "facts": len(verdicts),
           "facts_per_chunk": {"median": st.median(n_facts), "mean": round(st.mean(n_facts), 2),
                               "min": min(n_facts), "max": max(n_facts)},
           "relational_share": round(sum(v["relational"] for v in verdicts) / len(verdicts), 3),
           "inexpressible_share_of_relational": round(
               sum(v["relational"] and not v["expressible"] for v in verdicts)
               / max(1, sum(v["relational"] for v in verdicts)), 3),
           "judges": {}}
    held = [v for v in verdicts if v["held"]["lexical"]]
    out["lexical_held_on_named"] = round(sum(v["on_named"] for v in held) / max(1, len(held)), 3)
    out["lexical_held_verbatim"] = round(sum(v["verbatim"] for v in held) / max(1, len(held)), 3)
    out["held_on_named_share"] = round(len([v for v in held if v["on_named"]]) / len(verdicts), 3)
    for j in ("lexical", "nli+lex", "nli"):
        held = Counter(v["chunk_id"] for v in verdicts if v["held"][j])
        shares = [held[c] / per_chunk[c] for c in per_chunk]
        out["judges"][j] = {"held_share": round(sum(v["held"][j] for v in verdicts) / len(verdicts), 3),
                            "chunks_at": {str(t): sum(s >= t for s in shares) for t in THRESHOLDS},
                            "chunks_with_no_facts": len(rows) - len(per_chunk)}
    missed = [v for v in verdicts if not v["held"]["lexical"]]
    out["misses"] = len(missed)
    out["causes"] = {c: sum(v["cause"] == c for v in missed) for c in "abcd"}
    off = [v for v in verdicts if not v["on_named"]]
    out["not_on_named"] = len(off)
    out["causes_not_on_named"] = {c: sum(v.get("cause_named") == c for v in off) for c in "abcd"}
    out["crosstab"] = {f"relational={r} expressible={e} reached={h}": n
                       for (r, e, h), n in sorted(Counter((v["relational"], v["expressible"], v["reached"])
                                                          for v in missed).items())}
    return out


def do_score(a) -> None:
    from graph_coverage import Embedder
    from nli.scorer import Scorer

    run = run_dir(a.kb)
    out_dir = run / "fact_audit"
    rows = [r for r in read_jsonl(out_dir / "facts.jsonl") if r["prompt"] == PROMPT_VERSION]
    if not rows:
        raise SystemExit(f"no facts in {out_dir}; run `facts` first")
    scorer, embed = Scorer(), Embedder()
    texts = chunk_texts(a.kb, {r["chunk_id"] for r in rows})
    report = {"kb": a.kb, "prompt": PROMPT_VERSION, "llm": sorted({r["llm"] for r in rows}), "graphs": []}
    for name in a.graphs.split(","):
        summary, verdicts = score_graph(run, name, rows, texts, scorer, embed)
        with (out_dir / f"verdicts_{name}.jsonl").open("w") as f:
            for v in verdicts:
                f.write(json.dumps(v) + "\n")
        report["graphs"].append(summary)
        j = summary["judges"]
        print(f"{name}: {summary['facts']} facts in {summary['chunks']} chunks; held "
              + ", ".join(f"{k} {v['held_share']:.2f}" for k, v in j.items())
              + f"; on a named entity's card {summary['held_on_named_share']:.2f}"
              + f"; held verbatim {summary['lexical_held_verbatim']:.2f}"
              + f"; chunks at >=0.8 (lexical) {j['lexical']['chunks_at']['0.8']}; causes {summary['causes']}",
              flush=True)
    (out_dir / "report.json").write_text(json.dumps(report, indent=1))


# -- check -----------------------------------------------------------------------------------------


def do_check(a) -> None:
    run = run_dir(a.kb)
    out_dir = run / "fact_audit"
    verdicts = read_jsonl(out_dir / f"verdicts_{a.graph}.jsonl")
    texts = chunk_texts(a.kb, {v["chunk_id"] for v in verdicts})
    pick = random.Random(a.seed).sample(verdicts, min(a.n, len(verdicts)))
    lines = [f"# Fact audit hand check: {a.kb}, {a.graph}", "",
             "For each fact: is it a real, atomic claim of the chunk (fact ok)? Does the best card state it "
             "(held)? Compare with the judges.", ""]
    for i, v in enumerate(pick, 1):
        held = ", ".join(f"{k} {'yes' if x else 'no'}" for k, x in v["held"].items())
        lines += [f"## {i}. {v['fact']}", "",
                  f"- judges: {held}; cause {v.get('cause', '-')}; relational {v['relational']}, "
                  f"declared `{v['declared']}`, reached {v['reached']}, on a named entity's card "
                  f"{v['on_named']}, verbatim {v['verbatim']}",
                  "- fact ok: ☐ yes ☐ no   held: ☐ yes ☐ no", "",
                  "Chunk:", "", "> " + " ".join(texts[v["chunk_id"]].split())[:900], "",
                  "Best card:", "", "> " + " ".join((v["best_card"] or "(none)").split()), ""]
    path = out_dir / f"check_{a.graph}.md"
    path.write_text("\n".join(lines))
    print(path)


def main(argv: list[str]) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    f = sub.add_parser("facts")
    f.add_argument("--kb", required=True)
    f.add_argument("--llm", choices=("claude", "ollama"), default="ollama")
    f.add_argument("--ollama-url", default=OLLAMA_URL)
    f.add_argument("--n", type=int, default=100)
    f.add_argument("--seed", type=int, default=0)
    s = sub.add_parser("score")
    s.add_argument("--kb", required=True)
    s.add_argument("--graphs", default="c00,R_c16,F_c16")
    c = sub.add_parser("check")
    c.add_argument("--kb", required=True)
    c.add_argument("--graph", default="F_c16")
    c.add_argument("--n", type=int, default=30)
    c.add_argument("--seed", type=int, default=0)
    a = ap.parse_args(argv)
    {"facts": do_facts, "score": do_score, "check": do_check}[a.cmd](a)


if __name__ == "__main__":
    main(sys.argv[1:])
