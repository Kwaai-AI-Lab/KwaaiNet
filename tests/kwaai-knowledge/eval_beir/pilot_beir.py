"""DreamRAG on a BEIR sample, scored with BEIR's relevance labels (no LLM judge, no nugget gold).

One KB holds the sample, one document per chunk (chunk size above the longest abstract, no
overlap). Retrieval is scored at the document level: every returned chunk maps to its BEIR
doc-id, and every graph card maps to the documents its entity was extracted from (evidence
chunks, in stored order). nDCG@10 uses BEIR's graded qrels restricted to the sample, the same
convention as kwaai-attitude `beir.rs` / `analysis::ndcg_ranked` (linear gain, log2(rank+2),
ideal over the judged documents in the sample; identical-id exclusions removed).

Steps (resumable; state in <work>/state.json):

    export   one text file per doc-id (title + text, PX `clean_text`), questions.json
    init     `rag init --graph` (registers the KB in ~/.kwaainet/config.yaml)
    ingest   `rag sync` with --chunk-size 6000 --chunk-overlap 0
    eval c0v vector mode before any graph
    build    `rag graph build --graph-window 0` (abstracts are independent documents)
    c0       graph-only and graph-anchored (graph + chunks) evals, graph snapshot
    dreamN   `rag dream run`, then the same evals and a snapshot, N = 1..cycles

    python pilot_beir.py --cache <PX .cache dir> --kb-name BEIRscifact1 --work <dir> [--score]

The LLM answers `rag eval` generates are not scored; only the ranked retrieval is.
"""

from __future__ import annotations

import argparse
import html
import json
import math
import os
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import time
from pathlib import Path

BIN = os.environ.get("KWAAINET_BIN", str(Path.home() / "Source/KwaaiNet-attitude/core/target/release/kwaainet"))
OLLAMA = "http://localhost:11434"
EMBED = "nomic-embed-text"
LLM = "llama3.1:8b"
KWAAINET_HOME = Path.home() / ".kwaainet"
TOP_K = 20

# PX polar_nn/examples/kwaai_corpora.py clean_text, copied so this driver stands alone.
_TAG = re.compile(r"<[^>]+>")
_SRT_TIME = re.compile(r"\d{1,2}:\d{2}:\d{2}[.,]\d{1,3}\s*-->\s*\d{1,2}:\d{2}:\d{2}[.,]\d{1,3}")
_NUM_LINE = re.compile(r"(?m)^\s*\d+\s*$")
_URL = re.compile(r"https?://\S+")
_SPACED = re.compile(r"\b(?:[A-Za-z] ){3,}[A-Za-z]\b")
_CODEISH = re.compile(r"[{}\[\];=]{2,}|\b(?:var|div|span|class|href|function)\b\s*[=:(]")


def clean_text(t: str) -> str:
    t = html.unescape(_TAG.sub(" ", t))
    t = _SRT_TIME.sub(" ", t)
    t = _NUM_LINE.sub(" ", t)
    t = _URL.sub(" ", t)
    t = _SPACED.sub(lambda m: m.group(0).replace(" ", ""), t)
    t = _CODEISH.sub(" ", t)
    return " ".join(t.split())


# -- scoring --------------------------------------------------------------------------------------
def ndcg_at_k(ranked: list[list[str]], rels: list[dict[str, float]], k: int = 10) -> float:
    vals = []
    for lst, rel in zip(ranked, rels):
        if not rel:
            continue
        dcg = sum(rel.get(d, 0.0) / math.log2(r + 2) for r, d in enumerate(lst[:k]))
        ideal = sorted(rel.values(), reverse=True)[:k]
        idcg = sum(g / math.log2(r + 2) for r, g in enumerate(ideal))
        vals.append(dcg / idcg if idcg > 0 else 0.0)
    return sum(vals) / len(vals) if vals else float("nan")


def recall_at_k(ranked, rels, k=10) -> float:
    vals = [len(set(lst[:k]) & set(rel)) / len(rel) for lst, rel in zip(ranked, rels) if rel]
    return sum(vals) / len(vals)


def graph_index(db: Path) -> tuple[dict[str, list[int]], dict[int, list[int]]]:
    """Entity name -> entity ids, entity id -> evidence chunk ids, from a graph snapshot."""
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    by_name: dict[str, list[int]] = {}
    for k, v in con.execute("SELECT key, value FROM entities"):
        if len(k) != 8:
            continue
        eid = struct.unpack("<q", k)[0]
        node = json.loads(v)
        by_name.setdefault(node.get("name", ""), []).append(eid)
    ev: dict[int, list[int]] = {}
    for k, v in con.execute("SELECT key, value FROM entity_chunk"):
        if len(k) == 8:
            ev[struct.unpack("<q", k)[0]] = json.loads(v)
    con.close()
    return by_name, ev


def ranked_docs(rec: dict, chunk_doc: dict[int, str], gidx, cards: bool = True) -> tuple[list[str], dict]:
    """Doc-ids in retrieval order; a card contributes its entity's evidence documents."""
    out: list[str] = []
    seen: set[str] = set()
    stats = {"cards": 0, "cards_unmapped": 0, "chunks": 0}

    def add(d: str | None):
        if d and d not in seen:
            seen.add(d)
            out.append(d)

    for c in sorted(rec["retrieved"], key=lambda c: c["rank"]):
        if not c["synthetic"]:
            stats["chunks"] += 1
            add(chunk_doc.get(c["chunk_id"]) or doc_of_name(c["doc_name"]))
            continue
        m = re.match(r"^\[Graph: (.*)\]$", c["doc_name"])
        if not m or not cards:
            continue
        stats["cards"] += 1
        by_name, ev = gidx
        cids = [cid for eid in sorted(by_name.get(m.group(1), [])) for cid in ev.get(eid, [])]
        if not cids:
            stats["cards_unmapped"] += 1
        for cid in cids:
            add(chunk_doc.get(cid))
    return out, stats


def doc_of_name(name: str) -> str:
    return Path(name).stem


# -- driver ---------------------------------------------------------------------------------------
class Pilot:
    def __init__(self, a):
        self.a = a
        self.kb = a.kb_name
        self.work = Path(a.work)
        self.work.mkdir(parents=True, exist_ok=True)
        (self.work / "dumps").mkdir(exist_ok=True)
        (self.work / "snaps").mkdir(exist_ok=True)
        self.state_p = self.work / "state.json"
        self.state = json.loads(self.state_p.read_text()) if self.state_p.exists() else {"done": {}}

    def log(self, msg: str):
        line = f"[{time.strftime('%H:%M:%S')}] {msg}"
        print(line, flush=True)
        with open(self.work / "pilot.log", "a") as f:
            f.write(line + "\n")

    def save(self):
        tmp = self.state_p.with_suffix(".tmp")
        tmp.write_text(json.dumps(self.state, indent=2))
        tmp.replace(self.state_p)

    def step(self, key: str, fn):
        if key in self.state["done"]:
            return self.state["done"][key]
        self.log(f"start {key}")
        t0 = time.time()
        res = fn() or {}
        res["secs"] = round(time.time() - t0)
        self.state["done"][key] = res
        self.save()
        self.log(f"done {key} in {res['secs']} s")
        return res

    def run(self, args: list[str], logname: str) -> str:
        with open(self.work / logname, "a") as f:
            f.write(f"\n$ {' '.join(args)}\n")
            f.flush()
            p = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            f.write(p.stdout)
        if p.returncode != 0:
            raise SystemExit(f"command failed ({p.returncode}): {' '.join(args)}\n{p.stdout[-2000:]}")
        return p.stdout

    # paths
    def data_dir(self) -> Path:
        return KWAAINET_HOME / "rag" / self.kb

    def tenant(self) -> str:
        cfg = (KWAAINET_HOME / "config.yaml").read_text()
        m = re.search(rf"(?m)^  {re.escape(self.kb)}:\n(?:    .*\n)*?    tenant_id: (\S+)", cfg)
        if not m:
            raise SystemExit(f"{self.kb} not registered in config.yaml")
        return m.group(1)

    def graph_db(self) -> Path:
        return self.data_dir() / f"graph-{self.tenant()}.db"

    # steps
    def do_export(self):
        bd = Path(self.a.cache) / "beir"
        tag = f"s{self.a.stage}pct"
        corpus = json.loads((bd / f"{self.a.dataset}.json").read_text())
        view = json.loads((bd / f"{self.a.dataset}__{tag}.json").read_text())
        idx = json.loads((bd / f"sample_{self.a.dataset}_{tag}.json").read_text())
        docs = self.work / "docs"
        if docs.exists():
            shutil.rmtree(docs)
        docs.mkdir()
        in_sample = set(idx)
        for i in idx:
            (docs / f"{corpus['doc_ids'][i]}.txt").write_text(clean_text(corpus["texts"][i]) + "\n")
        qs, rels = [], []
        for qi, (q, rel, exc) in enumerate(zip(view["questions"], view["qrels"], view["exclude"])):
            r = {corpus["doc_ids"][d]: float(g) for d, g in rel if d in in_sample and g > 0}
            for d in exc:  # identical-id exclusions: never relevant, dropped from rankings
                r.pop(corpus["doc_ids"][d], None)
            qs.append({"id": str(qi), "question": q["q"], "expected_keywords": []})
            rels.append({"rels": r, "exclude": [corpus["doc_ids"][d] for d in exc]})
        (self.work / "questions.json").write_text(json.dumps(qs, indent=1))
        (self.work / "qrels.json").write_text(json.dumps(rels, indent=1))
        return {"docs": len(idx), "queries": len(qs), "max_chars": max(
            len(p.read_text()) for p in docs.iterdir())}

    def do_init(self):
        out = self.run([BIN, "rag", "init", "--kb", self.kb, "--embed-model", EMBED, "--graph"], "init.log")
        return {"tenant": self.tenant()}

    def do_ingest(self):
        self.run([BIN, "rag", "sync", str(self.work / "docs"), "--kb", self.kb, "--extensions", "txt",
                  "--chunk-size", "6000", "--chunk-overlap", "0"], "ingest.log")
        cd = self.chunk_doc()
        n_docs = len(set(cd.values()))
        return {"chunks": len(cd), "docs": n_docs}

    def chunk_doc(self) -> dict[int, str]:
        """chunk id -> doc-id, read from the KB's metadata store."""
        p = self.work / "chunk_doc.json"
        if p.exists():
            return {int(k): v for k, v in json.loads(p.read_text()).items()}
        m = chunk_map(self.data_dir())
        p.write_text(json.dumps(m))
        return m

    def snapshot(self, name: str):
        dst = self.work / "snaps" / f"{name}.db"
        src = sqlite3.connect(self.graph_db())
        out = sqlite3.connect(dst)
        src.backup(out)
        out.close()
        src.close()

    def do_eval(self, tag: str, mode: str):
        """Retrieval only: `rag query --json` per question (no answer generation; BEIR labels
        score the ranking). Records mirror `rag eval --dump-jsonl`'s `retrieved` field."""
        dump = self.work / "dumps" / f"{tag}.jsonl"
        stats = self.graph_size()
        qs = json.loads((self.work / "questions.json").read_text())
        with open(dump, "w") as f:
            for q in qs:
                p = subprocess.run([BIN, "rag", "query", q["question"], "--kb", self.kb, "--json",
                                    "-k", str(TOP_K), "--mode", mode],
                                   capture_output=True, text=True)
                if p.returncode != 0:
                    raise SystemExit(f"rag query failed for q{q['id']}: {p.stderr[-1500:]}")
                res = json.loads(p.stdout[p.stdout.index("["):])
                f.write(json.dumps({
                    "qid": q["id"], "mode": mode, "run_tag": tag, **stats,
                    "retrieved": [{"rank": r["rank"] - 1, "chunk_id": None,
                                   "synthetic": r["doc"].startswith("[Graph:"),
                                   "doc_name": r["doc"], "score": r["score"]} for r in res],
                }) + "\n")
        return {"records": len(qs)}

    def graph_size(self) -> dict:
        try:
            con = sqlite3.connect(f"file:{self.graph_db()}?mode=ro", uri=True)
            e = con.execute("SELECT count(*) FROM entities").fetchone()[0]
            r = con.execute("SELECT count(*) FROM relations").fetchone()[0]
            con.close()
            return {"graph_entities": e, "graph_relations": r}
        except sqlite3.Error:
            return {"graph_entities": 0, "graph_relations": 0}

    def urls(self) -> str:
        return self.a.inference_urls or OLLAMA

    def remaining_ids(self) -> list[int]:
        """Chunks with no extraction recorded yet (a stopped build resumes from these)."""
        try:
            con = sqlite3.connect(f"file:{self.graph_db()}?mode=ro", uri=True)
            done = {struct.unpack("<q", k)[0] for (k,) in con.execute("SELECT key FROM chunk_entity") if len(k) == 8}
            con.close()
        except sqlite3.Error:
            done = set()
        return sorted(set(self.chunk_doc()) - done)

    def do_build(self):
        rest = self.remaining_ids()
        args = [BIN, "rag", "graph", "build", "--kb", self.kb, "--model", LLM,
                "--inference-urls", self.urls(), "--workers", str(self.a.workers), "--graph-window", "0"]
        if len(rest) < len(self.chunk_doc()):
            ids = self.work / "build_rest_ids.txt"
            ids.write_text("\n".join(map(str, rest)) + "\n")
            args += ["--chunk-ids", str(ids)]
        out = self.run(args, "build.log")
        return {"hosts": self.urls(), "workers": self.a.workers, "chunks_this_run": len(rest),
                "tail": out.strip().splitlines()[-6:]}

    def do_dream(self):
        out = self.run([BIN, "rag", "dream", "run", "--kb", self.kb, "--model", LLM,
                        "--inference-urls", self.urls(), "--workers", str(self.a.workers),
                        "--max-completions", str(self.a.completions)], "dream.log")
        return {"hosts": self.urls(), "workers": self.a.workers, "tail": out.strip().splitlines()[-12:]}

    def graph_stats(self):
        out = self.run([BIN, "rag", "graph", "stats", "--kb", self.kb], "stats.log")
        return {"stats": out.strip().splitlines()[-8:]}

    def main(self):
        s = self.step
        s("export", self.do_export)
        s("init", self.do_init)
        s("ingest", self.do_ingest)
        s("eval_c0_vector", lambda: self.do_eval("c0_vector", "vector"))
        s("build", self.do_build)
        s("stats_c0", self.graph_stats)
        s("snap_c0", lambda: self.snapshot("c00"))
        for mode in ("graph-only", "graph"):
            s(f"eval_c0_{mode}", lambda m=mode: self.do_eval(f"c0_{m}", m))
        for c in range(1, self.a.cycles + 1):
            s(f"dream_{c}", self.do_dream)
            s(f"stats_c{c}", self.graph_stats)
            s(f"snap_c{c}", lambda c=c: self.snapshot(f"c{c:02d}"))
            for mode in ("graph-only", "graph"):
                s(f"eval_c{c}_{mode}", lambda m=mode, c=c: self.do_eval(f"c{c}_{m}", m))
        self.score()

    def score(self):
        rels_all = json.loads((self.work / "qrels.json").read_text())
        cd = self.chunk_doc()
        rows = []
        for dump in sorted((self.work / "dumps").glob("*.jsonl")):
            tag = dump.stem
            c = tag.split("_", 1)[0]
            snap = self.work / "snaps" / f"c{int(c[1:]):02d}.db"
            gidx = graph_index(snap) if snap.exists() else ({}, {})
            recs = {r["qid"]: r for r in map(json.loads, open(dump))}
            mode = next(iter(recs.values()))["mode"]
            variants = [(tag, True)] + ([(tag + "/chunks", False)] if mode == "graph" else [])
            for vtag, cards in variants:
                ranked, rels, agg = [], [], {"cards": 0, "cards_unmapped": 0, "chunks": 0}
                for qi, rq in enumerate(rels_all):
                    rec = recs.get(str(qi))
                    lst, st = ranked_docs(rec, cd, gidx, cards) if rec else ([], {})
                    for k in agg:
                        agg[k] += st.get(k, 0)
                    lst = [d for d in lst if d not in rq["exclude"]]
                    ranked.append(lst)
                    rels.append(rq["rels"])
                n = len(rels_all)
                rows.append({"tag": vtag, "ndcg@10": ndcg_at_k(ranked, rels), "recall@10": recall_at_k(ranked, rels),
                             "docs_returned_mean": sum(len(x) for x in ranked) / n,
                             "cards_per_q": agg["cards"] / n, "unmapped_cards_per_q": agg["cards_unmapped"] / n,
                             "chunks_per_q": agg["chunks"] / n,
                             "graph_entities": next(iter(recs.values()))["graph_entities"],
                             "graph_relations": next(iter(recs.values()))["graph_relations"]})
        (self.work / "scores.json").write_text(json.dumps(rows, indent=1))
        print(f"{"run":<22}{'nDCG@10':>9}{'R@10':>7}{'docs':>6}{'cards':>7}{'unmap':>7}{'ents':>7}{'rels':>7}")
        for r in rows:
            print(f"{r["tag"]:<22}{r['ndcg@10']:>9.3f}{r['recall@10']:>7.3f}{r['docs_returned_mean']:>6.1f}"
                  f"{r['cards_per_q']:>7.1f}{r['unmapped_cards_per_q']:>7.1f}{r['graph_entities']:>7}{r['graph_relations']:>7}")


def chunk_map(data_dir: Path) -> dict[int, str]:
    """chunk id -> doc-id from the KB's metadata store (doc name is `<doc-id>.txt`)."""
    # meta_store.rs: chunks(key = tenant uuid (16 bytes) + chunk id (i64 LE), value = JSON ChunkMeta)
    dbs = sorted(data_dir.glob("*.db"))
    for p in dbs:
        con = sqlite3.connect(f"file:{p}?mode=ro", uri=True)
        tabs = [r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table'")]
        if "chunks" in tabs:
            m = {struct.unpack("<q", k[16:24])[0]: doc_of_name(json.loads(v)["doc_name"])
                 for k, v in con.execute("SELECT key, value FROM chunks") if len(k) == 24}
            con.close()
            return m
        con.close()
    raise SystemExit(f"no chunks table in {data_dir} ({[p.name for p in dbs]})")


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--cache", required=True, help="PX polar_nn/embeddings/.cache")
    ap.add_argument("--dataset", default="scifact")
    ap.add_argument("--stage", type=int, default=1, choices=[1, 10, 100])
    ap.add_argument("--kb-name", required=True)
    ap.add_argument("--work", required=True)
    ap.add_argument("--cycles", type=int, default=3)
    ap.add_argument("--completions", type=int, default=50)
    ap.add_argument("--workers", type=int, default=2)
    ap.add_argument("--inference-urls", help="comma-separated (http://, p2p://, mux://) for build and dream; "
                    "default local Ollama. Recorded per step in state.json, since outputs can differ by host")
    ap.add_argument("--score", action="store_true")
    a = ap.parse_args(argv)
    p = Pilot(a)
    p.score() if a.score else p.main()


if __name__ == "__main__":
    main(sys.argv[1:])
