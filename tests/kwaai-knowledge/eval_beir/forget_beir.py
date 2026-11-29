"""DreamRAG controlled forgetting on a BEIR sample: recall drop against memory drop.

DreamRAG's hypothesis is compression: once dreaming has consolidated a chunk (short-term
memory) into the graph (long-term memory), memory can shrink while recall drops less than
memory does. This driver dreams with `--forget` (consolidation marks honoured), snapshots
the graph after every cycle, and scores several ways of forgetting the consolidated chunks
with kwaai-attitude `forget-bench` (binary withholding, a random control, and graded codes
in the corpus PCA frame, uniform or budgeted by how much of a chunk its cards explain).

Steps (resumable; state in <work>/state.json, as pilot_beir.py):

    export / init / ingest       as pilot_beir.py (one document per chunk)
    seed_graph (optional)        copy an existing post-build graph snapshot in (--seed-graph)
    build                        `rag graph build --graph-window 0` for chunks not yet extracted
    snap c00
    dreamN                       `rag dream run --forget --max-completions C`, snapshot cNN
    export_bench                 chunk vectors from the store, query vectors from Ollama,
                                 per-snapshot cards / links / consolidation / graph bytes
    bench                        forget-bench per snapshot -> bench/<snap>.json

    python forget_beir.py --cache <PX .cache dir> --dataset nfcorpus --kb-name BEIRnfcorpus1gf \
        --work <dir> --cycles 8 --completions 300 --workers 10 --inference-urls <urls>
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import struct
import subprocess
import sys
import urllib.request
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
from pilot_beir import BIN, EMBED, LLM, OLLAMA, Pilot, doc_of_name  # noqa: E402

BENCH = os.environ.get(
    "FORGET_BENCH_BIN",
    str(Path(__file__).resolve().parents[3] / "core/target/release/forget-bench"))
NOMIC_QUERY_PREFIX = "search_query: "


class Forget(Pilot):
    def main(self):
        s = self.step
        s("export", self.do_export)
        s("init", self.do_init)
        s("ingest", self.do_ingest)
        if self.a.seed_graph:
            s("seed_graph", self.do_seed)
        s("build", self.do_build)
        s("stats_c0", self.graph_stats)
        s("snap_c0", lambda: self.snapshot("c00"))
        for c in range(1, self.a.cycles + 1):
            s(f"dream_{c}", self.do_dream)
            s(f"stats_c{c}", self.graph_stats)
            s(f"snap_c{c}", lambda c=c: self.snapshot(f"c{c:02d}"))
        s("export_bench", self.export_bench)
        self.bench()

    def do_seed(self):
        """Start from an existing post-build graph of the same sample (chunk ids are content
        hashes, so they match); checked against this KB's chunks before it is used."""
        src = Path(self.a.seed_graph)
        con = sqlite3.connect(f"file:{src}?mode=ro", uri=True)
        linked = {struct.unpack("<q", k)[0] for (k,) in con.execute("SELECT key FROM chunk_entity") if len(k) == 8}
        con.close()
        ours = set(self.chunk_doc())
        foreign = linked - ours
        if foreign:
            raise SystemExit(f"seed graph links {len(foreign)} chunks this KB does not have")
        dst = self.graph_db()
        for suffix in ("", "-wal", "-shm"):
            Path(str(dst) + suffix).unlink(missing_ok=True)
        out = sqlite3.connect(dst)
        con = sqlite3.connect(f"file:{src}?mode=ro", uri=True)
        con.backup(out)
        con.close()
        out.close()
        return {"from": str(src), "chunks_linked": len(linked), "chunks": len(ours)}

    def do_build(self):
        if not self.remaining_ids():
            return {"skipped": "every chunk already has an extraction"}
        return super().do_build()

    def do_dream(self):
        out = self.run([BIN, "rag", "dream", "run", "--kb", self.kb, "--model", LLM,
                        "--inference-urls", self.urls(), "--workers", str(self.a.workers),
                        "--max-completions", str(self.a.completions), "--forget"], "dream.log")
        return {"hosts": self.urls(), "workers": self.a.workers, "tail": out.strip().splitlines()[-14:]}

    # -- bench inputs -----------------------------------------------------------------------
    def store_chunks(self):
        """(chunk ids sorted, vectors, text bytes, doc-ids) from the KB's stores."""
        tenant = self.tenant()
        con = sqlite3.connect(f"file:{self.data_dir() / 'metadata.db'}?mode=ro", uri=True)
        vecs = {}
        for k, v in con.execute("SELECT key, value FROM vectors"):
            if len(k) == 24 and k[:16].hex() == tenant.replace("-", ""):
                vecs[struct.unpack(">q", k[16:24])[0]] = np.frombuffer(v, dtype="<f4")
        con.close()
        con = sqlite3.connect(f"file:{self.data_dir() / (tenant + '.db')}?mode=ro", uri=True)
        meta = {}
        for k, v in con.execute("SELECT key, value FROM chunks"):
            if len(k) == 24:
                m = json.loads(v)
                meta[struct.unpack("<q", k[16:24])[0]] = (len(m["text"].encode()), doc_of_name(m["doc_name"]))
        con.close()
        if set(vecs) != set(meta):
            raise SystemExit(f"vector store has {len(vecs)} chunks, metadata {len(meta)}")
        ids = sorted(meta)
        return ids, np.stack([vecs[i] for i in ids]), [meta[i][0] for i in ids], [meta[i][1] for i in ids]

    def embed_queries(self, texts: list[str]) -> np.ndarray:
        out = []
        for i in range(0, len(texts), 32):
            body = json.dumps({"model": EMBED, "input": [NOMIC_QUERY_PREFIX + t for t in texts[i:i + 32]]})
            req = urllib.request.Request(f"{OLLAMA}/api/embed", body.encode(), {"Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=300) as r:
                out += json.loads(r.read())["embeddings"]
        return np.asarray(out, dtype="<f4")

    def export_bench(self):
        bd = self.work / "bench"
        bd.mkdir(exist_ok=True)
        ids, vecs, tbytes, docs = self.store_chunks()
        row = {cid: r for r, cid in enumerate(ids)}
        doc_ids = sorted(set(docs))
        doc_ix = {d: i for i, d in enumerate(doc_ids)}
        np.save(bd / "chunks.npy", vecs)
        qs = json.loads((self.work / "questions.json").read_text())
        np.save(bd / "queries.npy", self.embed_queries([q["question"] for q in qs]))
        qrels = json.loads((self.work / "qrels.json").read_text())
        rels = [[[doc_ix[d], g] for d, g in sorted(q["rels"].items()) if d in doc_ix] for q in qrels]
        if any(not r for r in rels):
            raise SystemExit("a query has no judged document among the KB's chunks")
        bench = {"chunk_ids": ids, "chunk_doc": [doc_ix[d] for d in docs], "doc_ids": doc_ids,
                 "chunk_text_bytes": tbytes, "rels": rels,
                 "exclude": [sorted(doc_ix[d] for d in q["exclude"] if d in doc_ix) for q in qrels]}
        (bd / "bench.json").write_text(json.dumps(bench))
        snaps = sorted((self.work / "snaps").glob("c*.db"))
        out = {}
        for snap in snaps:
            out[snap.stem] = self.export_snapshot(snap, row, bd)
        return {"chunks": len(ids), "docs": len(doc_ids), "queries": len(qs), "snapshots": out}

    def export_snapshot(self, snap: Path, row: dict[int, int], bd: Path) -> dict:
        con = sqlite3.connect(f"file:{snap}?mode=ro", uri=True)
        ents, emb, ent_bytes, live = [], [], 0, set()
        for k, v in con.execute("SELECT key, value FROM entities"):
            if len(k) != 8:
                continue
            live.add(struct.unpack("<q", k)[0])
            n = json.loads(v)
            e = n.get("embedding") or []
            if not e:
                continue
            ents.append(struct.unpack("<q", k)[0])
            emb.append(e)
            text = "".join([n.get("name", ""), n.get("entity_type", ""), n.get("description", ""),
                            "".join(n.get("aliases") or []), json.dumps(n.get("fields") or {})])
            ent_bytes += len(text.encode())
        erow = {e: i for i, e in enumerate(ents)}
        ent_chunk = {struct.unpack("<q", k)[0]: json.loads(v) for k, v in con.execute("SELECT key, value FROM entity_chunk") if len(k) == 8}
        chunk_ent = {struct.unpack("<q", k)[0]: json.loads(v) for k, v in con.execute("SELECT key, value FROM chunk_entity") if len(k) == 8}
        rel_bytes, rel_text, n_rel = 0, 0, 0
        for _, v in con.execute("SELECT key, value FROM relations"):
            r = json.loads(v)
            t = len(r.get("relation_type", "").encode())
            rel_bytes += 16 + t
            rel_text += t
            n_rel += 1
        tabs = {t for (t,) in con.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        marks: dict[int, set[int]] = {}
        if "chunk_entity_processed" in tabs:
            for cid, eid in con.execute("SELECT chunk_id, entity_id FROM chunk_entity_processed"):
                marks.setdefault(cid, set()).add(eid)
        con.close()
        dim = len(emb[0]) if emb else 0
        evidence = [[row[c] for c in ent_chunk.get(e, []) if c in row] for e in ents]
        linked_ids = {cid: [e for e in chunk_ent.get(cid, []) if e in live] for cid in row}
        linked = [[erow[e] for e in linked_ids[cid] if e in erow] for cid in sorted(row, key=row.get)]
        # graph.rs consolidated_chunks: every live linked entity has marked the chunk
        consolidated = sorted(row[cid] for cid, ls in linked_ids.items()
                              if ls and all(e in marks.get(cid, ()) for e in ls))
        order = sorted(row, key=row.get)
        mark_share = [(sum(e in marks.get(cid, ()) for e in linked_ids[cid]) / len(linked_ids[cid]))
                      if linked_ids[cid] else 0.0 for cid in order]
        link_bytes = 8 * sum(len(v) for v in ent_chunk.values()) + 8 * sum(len(v) for v in chunk_ent.values())
        graph_text = ent_bytes + rel_text
        graph_bytes = ent_bytes + len(ents) * (4 * dim + 8) + rel_bytes + link_bytes
        if emb:
            np.save(bd / f"cards_{snap.stem}.npy", np.asarray(emb, dtype="<f4"))
        meta = {"entities": len(ents), "relations": n_rel, "marked_pairs": sum(len(v) for v in marks.values())}
        (bd / f"snap_{snap.stem}.json").write_text(json.dumps({
            "n_cards": len(ents), "evidence": evidence, "linked": linked, "consolidated": consolidated,
            "mark_share": mark_share,
            "graph_bytes": graph_bytes, "graph_text_bytes": graph_text, "meta": meta}))
        return {**meta, "consolidated": len(consolidated), "graph_bytes": graph_bytes}

    def bench(self):
        bd = self.work / "bench"
        rows = []
        for sj in sorted(bd.glob("snap_c*.json")):
            name = sj.stem[len("snap_"):]
            out = bd / f"{name}.json"
            p = subprocess.run([BENCH, "--dir", str(bd), "--snap", name, "--out", str(out)],
                               capture_output=True, text=True)
            if p.returncode != 0:
                raise SystemExit(f"forget-bench {name} failed ({p.returncode}): {p.stderr}")
            r = json.loads(out.read_text())
            rows.append(r)
            self.log(f"bench {name}: consolidated {r['consolidated']}/{r['n_chunks']}, nDCG full {r['ndcg_full']:.3f}")
        summary = [{"snapshot": r["snapshot"], "consolidated": r["consolidated"], "n_chunks": r["n_chunks"],
                    "graph_bytes": r["graph_bytes"], "stm_bytes": r["stm_bytes"], "codec_bytes": r["codec_bytes"],
                    "points": r["points"]} for r in rows]
        (self.work / "forget_summary.json").write_text(json.dumps(summary, indent=1))
        print(f"{'snap':<5}{'arm':<32}{'bits':>6}{'nDCG':>8}{'drop':>8}{'memSTM':>8}{'mem':>8}{'memTxt':>8}")
        for r in rows:
            for pt in r["points"]:
                print(f"{r['snapshot']:<5}{pt['arm']:<32}{pt['bits']:>6.0f}{pt['ndcg@10']:>8.3f}"
                      f"{pt['recall_drop']:>8.3f}{pt['memory_stm_ratio']:>8.3f}{pt['memory_ratio']:>8.3f}"
                      f"{pt['memory_text_ratio']:>8.3f}")


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--cache", required=True, help="PX polar_nn/embeddings/.cache")
    ap.add_argument("--dataset", default="scifact")
    ap.add_argument("--stage", type=int, default=1, choices=[1, 10, 100])
    ap.add_argument("--kb-name", required=True)
    ap.add_argument("--work", required=True)
    ap.add_argument("--cycles", type=int, default=8)
    ap.add_argument("--completions", type=int, default=300)
    ap.add_argument("--workers", type=int, default=10)
    ap.add_argument("--inference-urls")
    ap.add_argument("--seed-graph", help="post-build graph snapshot of the same sample to start from")
    ap.add_argument("--bench-only", action="store_true", help="re-export and re-run forget-bench")
    a = ap.parse_args(argv)
    f = Forget(a)
    if a.bench_only:
        f.state["done"].pop("export_bench", None)
        f.step("export_bench", f.export_bench)
        f.bench()
    else:
        f.main()


if __name__ == "__main__":
    main(sys.argv[1:])
