#!/usr/bin/env python3
"""DreamRAG forgetting: does recall track what dreaming archives in the graph, and does forgetting
consolidated short-term memory cost anything? Plan: projects/kwaai-knowledge/plans/DreamRAG-Forgetting-plan.md.

Short-term memory is the chunk store, long-term memory the graph; every eval queries the graph only
(`rag eval --mode graph-only`, entity cards, no chunk text). From one no-seed cycle-0 graph, three
arms dream with relation completion, `COMPLETIONS` per cycle, or with `--token-budget B` a fixed
compute budget of B dream-LLM tokens per cycle (unspendable budget is left unspent, so the x-axis
can be cumulative tokens: equal units of computation across arms, KBs and stages):
  R   retain   dream may read every chunk on every cycle (marks recorded, not honoured)
  F   forget   `dream run --forget`: chunks an accepted completion already read are withheld
  R2  repeat of R from the same cycle 0, for the run-to-run noise floor
Chunks are never deleted; the marks live in the graph DB, so every snapshot carries its own
forgetting state and one ingest serves every run.

Per snapshot: x = graph coverage (graph_coverage.py: gold nuggets entailed by some entity card),
y1 = retrieval coverage of the in-prompt graph cards, y2 = answer recall (both metrics.py).

Staged: each KB runs at 1%, then 10%, then 100% of its corpus, each a full end-to-end pass. The
slice is the first `pct`% of every document in reading order (ceil, so every document contributes
at 1%): a single prefix of the whole KB would put 1% inside one document and keep 2-4 questions.
The cycle-0 graph is built from the slice alone (`graph build --chunk-ids`), and the slice gold is
the nuggets with a gold passage inside it, in work/gold/<KB>_p<pct>_gold.json.

    .venv/bin/python pilot/dream_forget.py --kb NIST --pct 1            # resumable
    .venv/bin/python pilot/dream_forget.py --kb NIST --pct 1 --score    # graph coverage + metrics only

Cycle 0 is always built here, never reused from Eval v2: the KB's ontology is chosen from the
library (`graph schema select`), then extraction runs no-seed, `--no-relations --graph-window 1`,
at temperature 0. D6 never leaves this Mac: its LLM calls go to the local Ollama only, its
ontology and questions are read from outside the tracked tree, and its results are never committed.

1% and 10% may score against draft (`_verified`) gold; 100% refuses to run without frozen gold.

`--score` mid-run is safe for steps that stay done, but a step redone after scoring (a failed
dream or eval retried) leaves its old coverage/metrics rows behind: delete them first.

NLI scoring (graph coverage and metrics) runs after every dream and eval, so the NLI model and the
LLM never share this Mac's memory. State/progress/log in results/dream_forget/<KB>_p<pct>/.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import time
import traceback
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "driver"))
import build  # noqa: E402
from build import LOCAL_URL, PEERS, clone, graph_score, restore_metadata, sqlite_copy  # noqa: E402
from common import KBS, KNOWLEDGE_TESTS, REPO, RESULTS, WORK, data_dir, read_jsonl, tenant_of  # noqa: E402
from metrics import REACHABLE  # noqa: E402
from run_experiment import restore_graph  # noqa: E402

EVAL2 = Path(__file__).resolve().parents[1]
BIN = os.environ.get("KWAAINET_BIN", str(Path.home() / ".cargo/bin/kwaainet-forget"))
build.KWAAINET = BIN  # graph_score runs `rag graph score`: the binary that dreamed
MODEL = "llama3.1:8b"
PRIVATE = {"D6"}  # LLM calls stay on this Mac
# DeepSea and Climate are out: their ontologies are stubs (#248).
FORGET_KBS = ("Manhattan_v3", "Legal", "NIST", "Astrophysics", "D6")
PCTS = (1, 10, 100)
ARMS = ("R", "F", "R2")
CYCLES = 16
COMPLETIONS = 50     # small steps, so the early rise of graph coverage has resolution
UNCAPPED = 100_000   # --max-completions under a token budget: the budget is the limit
WORKERS_PER_URL = 2  # metro-linux sheds load above ~2 concurrent requests
# Cycle-0 extraction answers run to 3072 tokens and hold a GPU slot far longer than a dream
# completion: at 2 per peer the Astrophysics 10% build met 808 502/503s and lost 16 chunks
# after two retry rounds, while both peers answered probes in < 30 ms (2026-10-21).
BUILD_WORKERS_PER_URL = 1
R2_EVAL_CYCLES = (1, 2, 4, 8, 16)
KEEP_SNAPSHOTS = {0, *R2_EVAL_CYCLES}  # plus each arm's latest; cards, dream.json, scores always kept
C0_REPEATS = 2
# What an eval may read besides the graph (Reza, 2026-10-26). "graph-only" runs every cycle;
# the two chunk views run where a graph snapshot is kept. "unforgotten" is the slice less the
# chunks this graph marks consolidated, by its own marks in every arm: for F what it can still
# see, for R and R2 what they would have released. At cycle 0 and on the empty graph nothing
# is consolidated, so there "unforgotten" is "all" and only "all" is run.
VIEWS = ("graph-only", "graph+unforgotten", "graph+all")
CHUNK_VIEWS = VIEWS[1:]
CHUNK_FILTER = re.compile(r"Chunk filter: (\d+) of (\d+) chunks retrievable \((\d+) listed, (\d+) withheld")
GENERATION_FAILURES = ("(error:", "(inference error:", "(no response")
MIN_FREE_PCT, MIN_FREE_GB = 20, 15
MIN_GOLD_IN_KB = 0.95
# Cycle 0's lost chunks: a request lost to a busy peer is re-extracted, up to this many more
# rounds; parse or truncation losses are deterministic at temperature 0, and tolerated up to
# this share of the slice (at least one chunk), recorded in the step result.
C0_RETRY_ROUNDS = 2
MAX_DETERMINISTIC_LOSS = 0.02
LOST_CHUNK = re.compile(r"entity extraction error for chunk (-?\d+): (.*)")
OUT_ROOT = RESULTS.parent / "dream_forget"  # gitignored: D6 results must never be committed
LIBRARY = KNOWLEDGE_TESTS / "ontologies"
# The ontology that is the KB's own corpus-scoped one (`schema select --own-corpus`).
OWN_CORPUS = {"Manhattan_v3": "manhattan-project-sources", "D6": "district-six-memoir"}
# D6's ontology and questions are not in the tracked tree.
D6_ONTOLOGY = Path(os.environ.get("D6_ONTOLOGY",
                                  REPO.parent / "KwaaiNet-ontsel/tests/kwaai-knowledge/ontologies/D6.yaml"))
D6_QUESTIONS = Path(os.environ.get("D6_QUESTIONS",
                                   REPO.parent / "KwaaiNet/tests/kwaai-knowledge/d6_eval_questions.json"))


def eval_tag(kb: str, pct: int, arm: str, c: int, rep: int, view: str = "graph-only") -> str:
    """Run tag (and, with ':' -> '_', dump stem) of one eval.

    The arm is always explicit: cycle 0 passes "0", the empty-graph floor "E0". Deriving "0" from
    c == 0, as d6_noseed.py does, made the floor overwrite cycle 0's dump."""
    return f"{kb}_df{pct}:{arm}:c{c:02d}:r{rep}:{view}"


def eval_key(arm: str, c: int, rep: int, view: str = "graph-only") -> str:
    """State key of one eval; graph-only keeps the key it had before the chunk views."""
    key = f"eval:{arm}:c{c:02d}:r{rep}"
    return key if view == "graph-only" else f"{key}:{view}"


def questions_of(path: Path) -> list[dict]:
    raw = json.loads(path.read_text())
    return raw if isinstance(raw, list) else raw["questions"]


class Run:
    def __init__(self, kb: str, pct: int, urls: list[str], cycles: int, token_budget: int | None = None,
                 c0_only: bool = False, capture: float | None = None, pairs: bool = False):
        if kb not in FORGET_KBS:
            raise SystemExit(f"unknown KB {kb}; one of {FORGET_KBS}")
        self.kb, self.pct, self.urls, self.cycles = kb, pct, urls, cycles
        self.token_budget, self.c0_only, self.capture, self.pairs = token_budget, c0_only, capture, pairs
        self.gold_src = self.source_gold()
        # A budgeted run is a different experiment from a completion-capped one: its own state.
        # Clone names are shared, so two runs of one KB and pct must not run at once.
        # Every budgeted run of a stage starts from one cycle-0 graph, built once by `--c0-only`.
        self.c0_dir = OUT_ROOT / f"{kb}_p{pct}_c0"
        # A capture-checked run (amendment 7) is a third experiment: its own state and clones,
        # so it can run beside an unchecked run of the same stage. So is one under per-(chunk, entity)
        # marks (amendment 8): without its own state it would resume a per-chunk run.
        self.out = (self.c0_dir if c0_only
                    else OUT_ROOT / (f"{kb}_p{pct}" + (f"_b{token_budget}" if token_budget else "")
                                     + (f"_cap{capture:g}" if capture else "")
                                     + ("_pairs" if pairs else "")))
        self.snap_dir, self.dumps, self.logs = self.out / "snapshots", self.out / "dumps", self.out / "logs"
        for d in (self.out, self.snap_dir, self.dumps, self.logs):
            d.mkdir(parents=True, exist_ok=True)
        self.ids_file, self.questions = self.out / "slice_chunk_ids.txt", self.out / "questions.json"
        self.state_path, self.progress_path = self.out / "state.json", self.out / "progress.json"
        self.st = json.loads(self.state_path.read_text()) if self.state_path.exists() else {"steps": {}}
        for v in self.st["steps"].values():
            if v.get("status") == "running":  # killed mid-step: retry without counting the attempt
                v["status"] = "pending"
                v["attempts"] = max(0, v.get("attempts", 1) - 1)
        self.save()

    def source_gold(self) -> Path:
        frozen, draft = WORK / "gold" / f"{self.kb}_gold.json", WORK / "gold" / f"{self.kb}_verified.json"
        if frozen.exists():
            return frozen
        if self.pct == 100:
            raise SystemExit(f"--pct 100 needs frozen gold ({frozen}); freeze the gold review first")
        if not draft.exists():
            raise SystemExit(f"no gold for {self.kb} ({draft})")
        return draft

    # -- bookkeeping -----------------------------------------------------------------------------
    def log(self, msg: str) -> None:
        line = f"[{time.strftime('%H:%M:%S')}] {msg}"
        print(line, flush=True)
        with (self.out / "run.log").open("a") as f:
            f.write(line + "\n")

    def save(self, current: str = "") -> None:
        self.state_path.write_text(json.dumps(self.st, indent=1))
        steps = self.st["steps"]
        failed = {k: v.get("error", "")[:200] for k, v in steps.items() if v.get("status") == "failed"}
        done = [v for v in steps.values() if v.get("status") == "done"]
        secs = [v["finished"] - v["started"] for v in done if "finished" in v]
        self.progress_path.write_text(json.dumps({
            "updated": time.strftime("%Y-%m-%dT%H:%M:%S"), "kb": self.kb, "pct": self.pct, "current": current,
            "done": len(done), "planned": self.planned(), "failed": failed,
            "mean_step_seconds": round(sum(secs) / len(secs)) if secs else None}, indent=1))

    def planned(self) -> int:
        dreams = len(ARMS) * self.cycles
        evals = 2 * C0_REPEATS + 1 + sum(len(self.eval_cycles(a)) for a in ARMS)
        chunk_evals = 2 + len(ARMS) * len(self.view_cycles()) * len(CHUNK_VIEWS)
        return 2 + dreams + evals + chunk_evals + 1

    def step(self, key: str, fn):
        s = self.st["steps"].get(key, {})
        if s.get("status") == "done":
            return s["result"]
        if s.get("attempts", 0) >= 2:
            raise RuntimeError(f"{key}: failed twice; needs a human")
        self.wait_for_resources(key)
        self.st["steps"][key] = {"status": "running", "attempts": s.get("attempts", 0) + 1, "started": time.time()}
        self.save(key)
        self.log(f"start {key}")
        try:
            res = fn()
        except KeyboardInterrupt:
            raise
        except BaseException as e:  # noqa: BLE001
            self.st["steps"][key].update(status="failed", error=f"{e!r}\n{traceback.format_exc()[-1500:]}")
            self.save()
            self.log(f"FAILED {key}: {e!r}")
            raise
        self.st["steps"][key].update(status="done", result=res, finished=time.time())
        self.save()
        self.log(f"done {key}: {json.dumps(res)[:300]}")
        return res

    def wait_for_resources(self, key: str) -> None:
        warned = False
        while True:
            out = subprocess.run(["memory_pressure"], capture_output=True, text=True).stdout
            m = re.search(r"free percentage:\s*(\d+)%", out)
            mem = int(m.group(1)) if m else None
            disk = shutil.disk_usage("/System/Volumes/Data").free / 2**30
            if (mem is None or mem >= MIN_FREE_PCT) and disk >= MIN_FREE_GB:
                return
            if not warned:
                self.log(f"WAITING before {key}: memory {mem}% free, disk {disk:.0f} GB free")
                warned = True
            time.sleep(60)

    def run(self, args: list[str], logname: str, env: dict | None = None) -> str:
        """Run a command, appending its output to logs/<logname>; returns this run's output."""
        logfile = self.logs / logname
        with logfile.open("a") as f:
            f.write(f"\n$ {' '.join(args)}\n")
            f.flush()
            start = f.tell()
            r = subprocess.run(args, stdout=f, stderr=subprocess.STDOUT, env={**os.environ, **(env or {})})
        if r.returncode != 0:
            raise RuntimeError(f"exit {r.returncode}: {' '.join(args[:5])} (see {logfile})")
        with logfile.open("rb") as f:
            f.seek(start)
            return f.read().decode("utf-8", "replace")

    # -- names and paths -------------------------------------------------------------------------
    def clone_name(self, role: str = "") -> str:
        return f"{self.kb}_df{self.pct}{'C' if self.capture else ''}{'P' if self.pairs else ''}{role}"

    def graph_db(self, name: str) -> Path:
        return data_dir(name) / f"graph-{tenant_of(name)}.db"

    def snap(self, arm: str, c: int) -> Path:
        return self.snap_dir / ("c00.db" if c == 0 else f"{arm}_c{c:02d}.db")

    def view_cycles(self) -> list[int]:
        """Cycles whose snapshot is kept, so the chunk views can be evaluated on them."""
        return [c for c in R2_EVAL_CYCLES if c <= self.cycles]

    def eval_cycles(self, arm: str) -> list[int]:
        if arm == "R2":
            return [c for c in R2_EVAL_CYCLES if c <= self.cycles]
        return list(range(1, self.cycles + 1))

    def library(self) -> Path:
        """The ontology library `schema select` chooses from. D6's adds its private ontology, so it
        is assembled under the gitignored results dir rather than read from the tracked tree."""
        if self.kb not in PRIVATE:
            return LIBRARY
        lib = OUT_ROOT / "_ontology_library_private"
        lib.mkdir(parents=True, exist_ok=True)
        for y in LIBRARY.glob("*.yaml"):
            shutil.copy(y, lib / y.name)
        if not D6_ONTOLOGY.exists():
            raise RuntimeError(f"D6 ontology not found at {D6_ONTOLOGY} (set D6_ONTOLOGY)")
        shutil.copy(D6_ONTOLOGY, lib / "D6.yaml")
        return lib

    # -- jobs ------------------------------------------------------------------------------------
    def chunks_by_doc(self) -> dict[str, list[tuple[int, int, bytes]]]:
        """doc_name -> [(chunk_index, chunk id, raw id bytes)] in reading order."""
        db = data_dir(self.kb) / f"{tenant_of(self.kb)}.db"
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        by: dict[str, list] = defaultdict(list)
        for k, v in con.execute("SELECT key, value FROM chunks"):
            raw = bytes(k)[-8:]
            m = json.loads(v)
            by[m["doc_name"]].append((m["chunk_index"], int.from_bytes(raw, "little", signed=True), raw))
        con.close()
        for rows in by.values():
            rows.sort()
        return by

    def do_slice(self) -> dict:
        """Chunk ids, gold and questions of the slice."""
        by = self.chunks_by_doc()
        all_ids = {cid for rows in by.values() for _, cid, _ in rows}
        ids = [cid for doc in sorted(by) for _, cid, _ in by[doc][:math.ceil(len(by[doc]) * self.pct / 100)]]
        self.ids_file.write_text(f"# {self.kb} p{self.pct}: first {self.pct}% of each document\n"
                                 + "\n".join(map(str, ids)) + "\n")
        in_slice = set(ids)
        full = json.loads(self.gold_src.read_text())
        passages = [gp["chunk_id"] for q in full["questions"] for n in q["nuggets"] for gp in n.get("gold_passages") or []]
        present = sum(p in all_ids for p in passages) / len(passages) if passages else 0.0
        if present < MIN_GOLD_IN_KB:
            raise RuntimeError(f"only {present:.0%} of {self.gold_src.name}'s gold passages are chunks of {self.kb}")
        if self.pct == 100:
            gold_qids = {q["id"] for q in full["questions"]}
            kept = full["questions"]
        else:
            kept = []
            for q in full["questions"]:
                ns = [n for n in q["nuggets"] if any(gp["chunk_id"] in in_slice for gp in n.get("gold_passages") or [])]
                if ns:
                    kept.append({**q, "nuggets": ns})
            (WORK / "gold" / f"{self.kb}_p{self.pct}_gold.json").write_text(json.dumps(
                {**full, "questions": kept,
                 "slice": {"kb": self.kb, "pct": self.pct, "chunks": len(ids), "source": self.gold_src.name}},
                indent=1))
            gold_qids = {q["id"] for q in kept if any(n.get("status") in REACHABLE for n in q["nuggets"])}
        qpath = D6_QUESTIONS if self.kb == "D6" else KNOWLEDGE_TESTS / KBS[self.kb].questions
        qs = [q for q in questions_of(qpath) if q["id"] in gold_qids]
        if not qs:
            raise RuntimeError(f"no question has a reachable nugget in the {self.pct}% slice")
        self.questions.write_text(json.dumps(qs, indent=1))
        reach = sum(n.get("status") in REACHABLE for q in kept for n in q["nuggets"])
        return {"chunks": len(ids), "of": len(all_ids), "documents": len(by), "questions": len(qs),
                "reachable_nuggets": reach, "gold_source": self.gold_src.name, "gold_in_kb": round(present, 3)}

    def slice_check(self, snapshot: Path) -> dict:
        """The cycle-0 graph was extracted from the slice only, with no relations."""
        raw = {cid: r for rows in self.chunks_by_doc().values() for _, cid, r in rows}
        wanted = {raw[int(l)] for l in self.ids_file.read_text().split("\n") if l and not l.startswith("#")}
        con = sqlite3.connect(f"file:{snapshot}?mode=ro", uri=True)
        keys = [bytes(k) for (k,) in con.execute("SELECT key FROM chunk_entity")]
        relations = con.execute("SELECT count(*) FROM relations").fetchone()[0]
        ontologies = con.execute("SELECT count(*) FROM metadata WHERE key = 'kb_doc_ontologies'").fetchone()[0]
        con.close()
        outside = [k.hex() for k in keys if k not in wanted]
        if outside or relations or not ontologies or not keys:
            raise RuntimeError(f"cycle-0 check failed: {len(keys)} chunks with entities, {len(outside)} outside "
                               f"the slice, {relations} relations, doc ontologies stored: {bool(ontologies)}")
        return {"chunks_with_entities": len(keys)}

    def reuse_c0(self) -> dict | None:
        """The stage's shared cycle 0 (`--c0-only`), copied in, if a budgeted run can use it."""
        if not self.token_budget:
            return None
        st = self.c0_dir / "state.json"
        built = json.loads(st.read_text())["steps"].get("c0", {}) if st.exists() else {}
        if built.get("status") != "done":
            return None
        if (self.c0_dir / "slice_chunk_ids.txt").read_text() != self.ids_file.read_text():
            raise RuntimeError(f"{self.c0_dir} was built from a different slice")
        for suffix in (".db", ".cards.jsonl", ".scores.json"):
            shutil.copy(self.c0_dir / "snapshots" / f"c00{suffix}", self.snap_dir / f"c00{suffix}")
        base = self.clone_name()
        clone(self.kb, base)
        restore_graph(self.snap("0", 0), base)
        processed = self.processed(base)
        if processed["processed"] or processed["dream_cycles"]:
            raise RuntimeError(f"shared cycle-0 graph carries dream state: {processed}")
        return {"reused": str(self.c0_dir), **built["result"]}

    def do_c0(self) -> dict:
        reused = self.reuse_c0()
        if reused:
            return reused
        base = self.clone_name()
        clone(self.kb, base)
        sel = [BIN, "rag", "graph", "schema", "select", "--kb", base, "--library", str(self.library())]
        if self.kb in OWN_CORPUS:
            sel += ["--own-corpus", OWN_CORPUS[self.kb]]
        selection = self.run(sel, "build.log")
        t0 = time.time()
        out = self.build(base, self.ids_file, reset=True)
        secs = round(time.time() - t0)
        drops = self.recover_lost(base, out)
        return self.finish_c0(base, selection, out, secs, drops)

    def finish_c0(self, base: str, selection: str, out: str, secs: int, drops: dict) -> dict:
        """Cycle 0 after extraction: checks, metadata, snapshot, cards, score."""
        ont = re.search(r"Ontology:\s+(.+)", out)
        if not ont or ont.group(1).startswith("none stored") or "never resolved" in out:
            raise RuntimeError(f"graph build ran without the selected ontology: {ont.group(0) if ont else 'no header'}")
        restore_metadata(self.kb, base)  # --reset-graph drops the document titles `rag eval` uses
        sqlite_copy(self.graph_db(base), self.snap("0", 0))
        check = self.slice_check(self.snap("0", 0))
        processed = self.processed(base)
        if processed["processed"] or processed["dream_cycles"]:
            raise RuntimeError(f"cycle-0 graph already carries dream state: {processed}")
        self.cards(base, self.snap("0", 0))
        score = graph_score(base, save_to=self.snap("0", 0).with_suffix(".scores.json"))
        chosen = [" ".join(l.split()) for l in selection.splitlines() if "next:" in l]
        return {"seconds": secs, "ontology": ont.group(1).strip(), "selection": chosen, **check,
                "drops": drops, "score": score}

    def build(self, name: str, ids_file: Path, reset: bool) -> str:
        return self.run([BIN, "rag", "graph", "build", "--kb", name, "--model", MODEL,
                         "--inference-urls", ",".join(self.urls),
                         "--workers", str(BUILD_WORKERS_PER_URL * len(self.urls)),
                         "--no-relations", "--graph-window", "1", *(["--reset-graph"] if reset else []),
                         "--chunk-ids", str(ids_file)],
                        "build.log", env={"KWAAI_EXTRACTION_TEMPERATURE": "0"})

    @staticmethod
    def lost_chunks(out: str) -> tuple[dict, dict[int, str]]:
        """The build's loss counts, and each lost chunk's cause: 'request', 'truncated' or 'parse'."""
        m = re.search(r"Chunks lost:\s+(\d+) \(parse (\d+) · truncated (\d+) · request (\d+)\)"
                      r" · all entities filtered: (\d+)", out)
        if not m:
            raise RuntimeError("graph build printed no 'Chunks lost' line: binary predates the extraction fix")
        counts = dict(zip(("lost", "parse", "truncated", "request", "all_filtered"), map(int, m.groups())))
        causes = {}
        for cid, msg in LOST_CHUNK.findall(re.sub(r"\x1b\[[0-9;]*m", "", out)):
            causes[int(cid)] = ("truncated" if "was cut off" in msg
                                else "parse" if "did not parse" in msg else "request")
        if len(causes) != counts["lost"]:
            raise RuntimeError(f"build counted {counts['lost']} lost chunks but named {len(causes)}")
        return counts, causes

    def recover_lost(self, base: str, out: str) -> dict:
        """Re-extract chunks lost to requests; tolerate few deterministic losses; else fail."""
        first, causes = self.lost_chunks(out)
        rounds = 0
        while rounds < C0_RETRY_ROUNDS and (retry := [c for c, why in causes.items() if why == "request"]):
            rounds += 1
            retry_file = self.out / f"c0_retry{rounds}_chunk_ids.txt"
            retry_file.write_text("\n".join(map(str, retry)) + "\n")
            self.log(f"cycle 0: re-extracting {len(retry)} chunks lost to requests (round {rounds})")
            _, again = self.lost_chunks(self.build(base, retry_file, reset=False))
            causes = {**{c: w for c, w in causes.items() if c not in retry}, **again}
        return self.settle_losses(first, causes, rounds)

    def settle_losses(self, first: dict, causes: dict[int, str], rounds: int) -> dict:
        """Tolerate few lost chunks, or fail. A chunk lost to requests in every one of the
        1 + C0_RETRY_ROUNDS passes is chunk-specific, not a busy peer: on Astrophysics at 10%
        the same 7 chunks failed all three passes, several with HTTP 409 from the p2p relay
        (2026-10-22). It counts with the deterministic losses."""
        final = {w: sum(v == w for v in causes.values()) for w in ("request", "parse", "truncated")}
        if final["request"] and rounds < C0_RETRY_ROUNDS:
            raise RuntimeError(f"cycle 0: {final['request']} chunks lost to requests after only {rounds} retries")
        allowed = max(1, int(MAX_DETERMINISTIC_LOSS * len(self.slice_ids())))
        if sum(final.values()) > allowed:
            raise RuntimeError(f"cycle 0 lost {final} chunks' extraction, over the {allowed} tolerated")
        return {"first_pass": first, "retry_rounds": rounds, "final": final,
                "lost_chunk_ids": sorted(causes)}

    def finalize_c0(self) -> dict:
        """Finish a cycle 0 whose extraction and retries completed but failed the loss check,
        from the build already in the clone and its log, without re-extracting. Its result says so."""
        runs = (self.logs / "build.log").read_text().split("\n$ ")
        last_reset = max(i for i, r in enumerate(runs)
                         if r.startswith(BIN) and " graph build " in r.split("\n", 1)[0]
                         and "--reset-graph" in r.split("\n", 1)[0])
        selection = runs[last_reset - 1] if " schema select " in runs[last_reset - 1].split("\n", 1)[0] else ""
        out = runs[last_reset]
        first, causes = self.lost_chunks(out)
        rounds = 0
        for r in runs[last_reset + 1:]:
            head = r.split("\n", 1)[0]
            if " graph build " not in head or "--chunk-ids" not in head:
                continue
            rounds += 1
            ids_file = Path(head.split("--chunk-ids ", 1)[1].split()[0])
            retried = {int(l) for l in ids_file.read_text().split() if l.lstrip("-").isdigit()}
            _, again = self.lost_chunks(r)
            causes = {**{c: w for c, w in causes.items() if c not in retried}, **again}
        drops = {**self.settle_losses(first, causes, rounds), "finalized_from_existing_build": True}
        return self.finish_c0(self.clone_name(), selection, out, 0, drops)

    def slice_ids(self) -> list[int]:
        return [int(l) for l in self.ids_file.read_text().split("\n") if l and not l.startswith("#")]

    def processed(self, name: str) -> dict:
        out = subprocess.run([BIN, "rag", "graph", "processed", "--kb", name, "--json"],
                             capture_output=True, text=True, check=True).stdout
        return json.loads(out[out.index("{"):])

    def cards(self, name: str, snapshot: Path) -> int:
        dest = snapshot.with_suffix(".cards.jsonl")
        with dest.open("w") as f:
            subprocess.run([BIN, "rag", "graph", "cards", "--kb", name], stdout=f, check=True)
        return len(read_jsonl(dest))

    def prune(self, arm: str, c: int) -> None:
        """Drop the graph DB of a snapshot no eval or later dream needs (its sidecars stay)."""
        if c in KEEP_SNAPSHOTS:
            return
        db = self.snap(arm, c)
        for p in (db, db.with_name(db.name + "-wal"), db.with_name(db.name + "-shm")):
            p.unlink(missing_ok=True)

    def do_dream(self, arm: str, c: int) -> dict:
        name = self.clone_name(arm)
        clone(self.kb, name)
        restore_graph(self.snap(arm, c - 1) if c > 1 else self.snap("0", 0), name)
        args = [BIN, "rag", "dream", "run", "--kb", name, "--model", MODEL,
                "--inference-urls", ",".join(self.urls), "--workers", str(WORKERS_PER_URL * len(self.urls)),
                *(["--max-completions", str(UNCAPPED), "--token-budget", str(self.token_budget)]
                  if self.token_budget else ["--max-completions", str(COMPLETIONS)])]
        if arm == "F":
            args.append("--forget")
        if self.capture:
            args += ["--capture-check", f"{self.capture:g}"]
        t0 = time.time()
        self.run(args, f"dream_{arm}.log")
        report = data_dir(name) / f"dream-report-{tenant_of(name)}.json"
        if not report.exists() or report.stat().st_mtime < t0:
            raise RuntimeError(f"dream wrote no fresh report ({report})")
        rep = json.loads(report.read_text())
        if rep["cycle_errors"]:
            raise RuntimeError(f"dream cycle had errors: {rep['cycle_errors'][:3]}")
        if rep.get("cycle") != c:
            raise RuntimeError(f"report says cycle {rep.get('cycle')}, expected {c}: snapshot chain broken")
        sqlite_copy(self.graph_db(name), self.snap(arm, c))
        shutil.copy(report, self.snap(arm, c).with_suffix(".dream.json"))
        n_cards = self.cards(name, self.snap(arm, c))
        score = graph_score(name, save_to=self.snap(arm, c).with_suffix(".scores.json"))
        # Cycle c-1's eval ran before this dream, and a retried dream restores from c-1, so it is
        # only safe to drop once this cycle's snapshot exists.
        if c > 1:
            self.prune(arm, c - 1)
        # Dream's name-search fallback (entities with no linked chunk) reads every chunk of the KB,
        # not only the slice; a mark outside the slice is an accepted completion that read past it.
        sliced = {int(l) for l in self.ids_file.read_text().split("\n") if l and not l.startswith("#")}
        con = sqlite3.connect(f"file:{self.snap(arm, c)}?mode=ro", uri=True)
        outside = sum(cid not in sliced for (cid,) in con.execute("SELECT chunk_id FROM chunk_processed"))
        con.close()
        work = rep["entities_summary_completed"] + rep["entities_type_completed"] + rep["entities_relations_added"]
        if self.token_budget and rep.get("llm_calls_without_usage"):
            raise RuntimeError(f"{rep['llm_calls_without_usage']} calls returned no token usage: "
                               "the cycle's compute is estimated, not measured")
        keys = ("chunks_marked", "chunks_consumed_rejected", "chunks_processed_total", "chunks_total",
                "entities_evidence_capped", "entities_skipped_forgotten",
                "llm_prompt_tokens", "llm_completion_tokens", "llm_calls", "llm_calls_without_usage",
                "token_budget", "items_deferred_by_budget", "capture_threshold", "chunks_capture_checked",
                "chunks_capture_failed", "chunks_capture_errors", "capture_probes", "capture_probes_answered",
                "capture_prompt_tokens", "capture_completion_tokens", "capture_calls")
        return {"seconds": round(time.time() - t0), "work": work, "saturated": work == 0, "cards": n_cards,
                "score": score, "marked_outside_slice": outside, **{k: rep.get(k) for k in keys}}

    def do_floor_snapshot(self) -> dict:
        """The cycle-0 graph with every entity, relation and link removed, metadata kept (the eval
        preamble reads document titles from it). Recall against it is what the model answers from
        pretraining alone: the floor graph-only recall should be read against."""
        dst = self.snap_dir / "empty.db"
        sqlite_copy(self.snap("0", 0), dst)
        con = sqlite3.connect(dst)
        for t in ("entities", "relations", "chunk_entity", "entity_chunk", "chunk_mentions",
                  "entity_timeline_v1", "interactions"):
            con.execute(f"DELETE FROM {t}")
        con.commit()
        left = con.execute("SELECT count(*) FROM entities").fetchone()[0]
        con.close()
        if left:
            raise RuntimeError(f"empty graph still has {left} entities")
        return {"snapshot": str(dst)}

    def do_eval(self, arm: str, c: int, rep: int, snapshot: Path | None = None,
                view: str = "graph-only") -> dict:
        name = self.clone_name("E")
        clone(self.kb, name)
        restore_graph(snapshot or self.snap(arm, c), name)
        tag = eval_tag(self.kb, self.pct, arm, c, rep, view)
        stem = tag.replace(":", "_")
        dump = self.dumps / f"{stem}.jsonl"
        dump.unlink(missing_ok=True)  # a retried eval must not append to a partial dump
        if view == "graph-only":
            mode = ["--mode", "graph-only"]
        else:
            mode = ["--mode", "graph+chunks", "--chunk-ids", str(self.ids_file)]
            if view == "graph+unforgotten":
                mode.append("--exclude-consolidated")
        t0 = time.time()
        out = self.run([BIN, "rag", "eval", "--kb", name, "--questions", str(self.questions),
                        "--inference-url", self.urls[(c + rep) % len(self.urls)], "--model", MODEL, "-k", "20", *mode,
                        "--output", str(self.dumps / f"{stem}.md"),
                        "--progress-file", str(self.dumps / f"{stem}.progress.json"),
                        "--dump-jsonl", str(dump), "--run-tag", tag], "eval.log")
        res: dict = {}
        if view != "graph-only":
            m = CHUNK_FILTER.search(out)
            if not m:
                raise RuntimeError(f"{tag}: the eval did not report its chunk filter")
            retrievable, kb_chunks, listed, withheld = map(int, m.groups())
            if listed != len(self.slice_ids()):
                raise RuntimeError(f"{tag}: {listed} chunks listed, the slice has {len(self.slice_ids())}")
            res = {"chunks_retrievable": retrievable, "chunks_withheld": withheld}
        recs = read_jsonl(dump)
        bad = [r["qid"] for r in recs if r["answer"].startswith(GENERATION_FAILURES)]
        if bad:
            raise RuntimeError(f"{len(bad)} generation failures in {dump.name}: {bad[:5]}")
        expected = len(questions_of(self.questions))
        if len(recs) != expected:
            raise RuntimeError(f"{dump.name} has {len(recs)} records, expected {expected}")
        return {"seconds": round(time.time() - t0), "records": len(recs), **res}

    def do_score(self) -> dict:
        """NLI phase: graph coverage of every snapshot's cards, then metrics.py over every dump."""
        from graph_coverage import coverage
        from nli.scorer import Scorer

        scorer = Scorer()
        cov_path = self.out / "graph_coverage.jsonl"
        done = {r["snapshot"] for r in read_jsonl(cov_path)} if cov_path.exists() else set()
        n = 0
        with cov_path.open("a") as f:
            for cards in sorted(self.snap_dir.glob("*.cards.jsonl")):
                snap = cards.name.removesuffix(".cards.jsonl")
                if snap in done:
                    continue
                res = coverage(self.clone_name(), cards, audit=20 if snap == "c00" or snap.endswith(f"c{self.cycles:02d}") else 0,
                               scorer=scorer)
                f.write(json.dumps({"snapshot": snap, **res}) + "\n")
                f.flush()
                n += 1
        del scorer
        metrics_out = self.out / "metrics.jsonl"
        dumps = sorted(str(p) for p in self.dumps.glob("*.jsonl"))
        self.run([sys.executable, str(EVAL2 / "metrics.py"), *dumps], "metrics.log",
                 env={"EVAL2_METRICS_OUT": str(metrics_out)})
        return {"coverage_rows_added": n, "metric_rows": len(read_jsonl(metrics_out))}

    # -- the queue -------------------------------------------------------------------------------
    def main(self, score_only: bool) -> None:
        self.log(f"dream_forget {self.kb} p{self.pct} start; binary {BIN}; urls {self.urls}; gold {self.gold_src.name}"
                 f"; {f'budget {self.token_budget} tokens/cycle' if self.token_budget else f'{COMPLETIONS} completions/cycle'}"
                 f"{f'; capture check {self.capture:g}' if self.capture else ''}"
                 f"{'; per-(chunk, entity) marks' if self.pairs else ''}")
        if not score_only:
            self.step("slice", self.do_slice)
            self.step("c0", self.do_c0)
            if self.c0_only:
                self.log("cycle 0 built; stopping (--c0-only)")
                return
            for rep in range(1, C0_REPEATS + 1):
                self.step(f"eval:0:c00:r{rep}", lambda rep=rep: self.do_eval("0", 0, rep))
            # Parametric floor: arm "E0" is the empty graph, evaluated like cycle 0.
            self.step("floor", self.do_floor_snapshot)
            for rep in range(1, C0_REPEATS + 1):
                self.step(f"eval:E0:c00:r{rep}",
                          lambda rep=rep: self.do_eval("E0", 0, rep, self.snap_dir / "empty.db"))
            # Nothing is consolidated yet: "unforgotten" is "all" (see VIEWS). On the empty graph
            # this is retrieval from the slice's chunks alone.
            self.step(eval_key("0", 0, 1, "graph+all"), lambda: self.do_eval("0", 0, 1, view="graph+all"))
            self.step(eval_key("E0", 0, 1, "graph+all"),
                      lambda: self.do_eval("E0", 0, 1, self.snap_dir / "empty.db", view="graph+all"))
            # Arms interleave cycle by cycle, so a run stopped early still compares R and F at
            # the same depth.
            for c in range(1, self.cycles + 1):
                for arm in ARMS:
                    self.step(f"dream:{arm}:c{c:02d}", lambda arm=arm, c=c: self.do_dream(arm, c))
                    if c in self.eval_cycles(arm):
                        self.step(eval_key(arm, c, 1), lambda arm=arm, c=c: self.do_eval(arm, c, 1))
                    if c in self.view_cycles():
                        for view in CHUNK_VIEWS:
                            self.step(eval_key(arm, c, 1, view),
                                      lambda arm=arm, c=c, view=view: self.do_eval(arm, c, 1, view=view))
        self.st["steps"].pop("score", None)  # always rescore: both phases skip what they already did
        self.step("score", self.do_score)
        self.log("dream_forget finished")


def main(argv: list[str]) -> None:
    ap = argparse.ArgumentParser(description="DreamRAG forgetting experiment driver")
    ap.add_argument("--kb", required=True, choices=FORGET_KBS)
    ap.add_argument("--pct", type=int, required=True, choices=PCTS, help="share of each document in the slice")
    ap.add_argument("--cycles", type=int, default=CYCLES)
    ap.add_argument("--token-budget", type=int, help="dream-LLM tokens per cycle, replacing the completion cap")
    ap.add_argument("--capture-check", type=float, nargs="?", const=1.0, metavar="SHARE",
                    help="mark a chunk consolidated only when the graph answers SHARE of its probes (amendment 7)")
    ap.add_argument("--pair-marks", action="store_true",
                    help="a run under per-(chunk, entity) marks (amendment 8): its own state and clones")
    ap.add_argument("--c0-finalize", action="store_true",
                    help="finish a --c0-only cycle 0 that failed its loss check, from the build in the clone")
    ap.add_argument("--c0-only", action="store_true",
                    help="build the stage's shared cycle 0 (in <KB>_p<pct>_c0/) and stop; budgeted runs reuse it")
    ap.add_argument("--score", action="store_true", help="only the NLI phase over what exists")
    ap.add_argument("--peers", default=",".join(PEERS),
                    help=f"GPU peers for a public KB (default: all of {sorted(PEERS)}); 'local' for this Mac")
    a = ap.parse_args(argv)
    if not Path(BIN).exists():
        raise SystemExit(f"{BIN} not installed (set KWAAINET_BIN)")
    if a.token_budget and "--token-budget" not in subprocess.run(
            [BIN, "rag", "dream", "run", "--help"], capture_output=True, text=True).stdout:
        raise SystemExit(f"{BIN} predates --token-budget (set KWAAINET_BIN)")
    if a.capture_check is not None:
        if not 0 < a.capture_check <= 1:
            raise SystemExit("--capture-check takes a share in (0, 1]")
        if a.c0_only or not a.token_budget:
            raise SystemExit("--capture-check is for a budgeted run that reuses the stage's cycle 0")
        if "--capture-check" not in subprocess.run(
                [BIN, "rag", "dream", "run", "--help"], capture_output=True, text=True).stdout:
            raise SystemExit(f"{BIN} predates --capture-check (set KWAAINET_BIN)")
    if a.pair_marks:
        if a.c0_only or not a.token_budget:
            raise SystemExit("--pair-marks is for a budgeted run that reuses the stage's cycle 0")
        if "for that entity" not in subprocess.run(
                [BIN, "rag", "dream", "run", "--help"], capture_output=True, text=True).stdout:
            raise SystemExit(f"{BIN} predates per-(chunk, entity) marks (set KWAAINET_BIN)")
    if a.kb in PRIVATE:
        urls = [LOCAL_URL]
    else:
        urls = [LOCAL_URL if p == "local" else f"p2p://{PEERS[p]}" for p in a.peers.split(",") if p]
    if a.c0_only and (a.token_budget or a.score):
        raise SystemExit("--c0-only builds cycle 0 only: no --token-budget or --score")
    run = Run(a.kb, a.pct, urls, a.cycles, a.token_budget, a.c0_only or a.c0_finalize, a.capture_check,
              a.pair_marks)
    if a.c0_finalize:
        if run.st["steps"].get("c0", {}).get("status") == "done":
            raise SystemExit("cycle 0 is already done")
        run.st["steps"]["c0"] = {"status": "pending", "attempts": 0}  # a human chose to finalize
        run.step("c0", run.finalize_c0)
        return
    run.main(a.score)


if __name__ == "__main__":
    main(sys.argv[1:])
