#!/usr/bin/env python3
"""DreamRAG forgetting: does recall track what dreaming archives in the graph, and does forgetting
consolidated short-term memory cost anything? Plan: projects/kwaai-knowledge/plans/DreamRAG-Forgetting-plan.md.

Short-term memory is the chunk store, long-term memory the graph; every eval queries the graph only
(`rag eval --mode graph-only`, entity cards, no chunk text). From one no-seed cycle-0 graph, three
arms dream with relation completion, `COMPLETIONS` per cycle:
  R   retain   dream may read every chunk on every cycle (marks recorded, not honoured)
  F   forget   `dream run --forget`: chunks an accepted completion already read are withheld
  R2  repeat of R from the same cycle 0, for the run-to-run noise floor
Chunks are never deleted; the marks live in the graph DB, so every snapshot carries its own
forgetting state and one ingest serves every run.

Per snapshot: x = graph coverage (graph_coverage.py: gold nuggets entailed by some entity card),
y1 = retrieval coverage of the in-prompt graph cards, y2 = answer recall (both metrics.py).

    .venv/bin/python pilot/dream_forget.py --kb Manhattan --smoke    # c0 + 2 cycles per arm
    .venv/bin/python pilot/dream_forget.py --kb Manhattan            # full run, resumable
    .venv/bin/python pilot/dream_forget.py --kb Manhattan --score    # graph coverage + metrics only

Cycle 0: a public KB reuses Eval v2's c00 snapshot (built without seed, `--no-relations
--graph-window 1`); D6's Eval v2 graph was seeded, so D6 is rebuilt here without the seed. D6 never
leaves this Mac: its LLM calls go to the local Ollama only, and its results are never committed.

`--score` mid-run is safe for steps that stay done, but a step redone after scoring (a failed
dream or eval retried) leaves its old coverage/metrics rows behind: delete them first.

NLI scoring (graph coverage and metrics) runs after every dream and eval, so the NLI model and the
LLM never share this Mac's memory. State/progress/log in results/dream_forget/<KB>/.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
import traceback
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "driver"))
import build  # noqa: E402
from build import LOCAL_URL, PEERS, clone, graph_score, restore_metadata, sqlite_copy  # noqa: E402
from common import KBS, KNOWLEDGE_TESTS, RESULTS, data_dir, read_jsonl, tenant_of  # noqa: E402
from run_experiment import restore_graph  # noqa: E402

EVAL2 = Path(__file__).resolve().parents[1]
BIN = os.environ.get("KWAAINET_BIN", str(Path.home() / ".cargo/bin/kwaainet-forget"))
build.KWAAINET = BIN  # graph_score runs `rag graph score`: the binary that dreamed
MODEL = "llama3.1:8b"
PRIVATE = {"D6"}  # LLM calls stay on this Mac
ARMS = ("R", "F", "R2")
CYCLES = 16
COMPLETIONS = 50     # small steps, so the early rise of graph coverage has resolution
WORKERS_PER_URL = 2  # metro-linux sheds load above ~2 concurrent requests
R2_EVAL_CYCLES = (1, 2, 4, 8, 16)
C0_REPEATS = 2
GENERATION_FAILURES = ("(error:", "(inference error:", "(no response")
MIN_FREE_PCT, MIN_FREE_GB = 20, 15
OUT_ROOT = RESULTS.parent / "dream_forget"  # gitignored: D6 results must never be committed
# Eval v2's cycle-0 snapshots; overridable because they are untracked and live in one checkout.
E2_SNAPSHOTS = Path(os.environ.get("EVAL2_SNAPSHOTS", RESULTS / "snapshots"))


def eval_tag(kb: str, arm: str, c: int, rep: int) -> str:
    """Run tag (and, with ':' -> '_', dump stem) of one eval.

    The arm is always explicit: cycle 0 passes "0", the empty-graph floor "E0". Deriving "0" from
    c == 0, as d6_noseed.py does, made the floor overwrite cycle 0's dump."""
    return f"{kb}_df:{arm}:c{c:02d}:r{rep}:graph-only"


class Run:
    def __init__(self, kb: str, urls: list[str], cycles: int, smoke: bool):
        if kb not in KBS:
            raise SystemExit(f"unknown KB {kb}; one of {sorted(KBS)}")
        self.kb, self.urls, self.smoke = kb, urls, smoke
        self.cycles = 2 if smoke else cycles
        self.out = OUT_ROOT / (f"{kb}_smoke" if smoke else kb)
        self.snap_dir, self.dumps, self.logs = self.out / "snapshots", self.out / "dumps", self.out / "logs"
        for d in (self.out, self.snap_dir, self.dumps, self.logs):
            d.mkdir(parents=True, exist_ok=True)
        self.state_path, self.progress_path = self.out / "state.json", self.out / "progress.json"
        self.st = json.loads(self.state_path.read_text()) if self.state_path.exists() else {"steps": {}}
        for v in self.st["steps"].values():
            if v.get("status") == "running":  # killed mid-step: retry without counting the attempt
                v["status"] = "pending"
                v["attempts"] = max(0, v.get("attempts", 1) - 1)
        self.save()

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
            "updated": time.strftime("%Y-%m-%dT%H:%M:%S"), "kb": self.kb, "current": current,
            "done": len(done), "planned": self.planned(), "failed": failed,
            "mean_step_seconds": round(sum(secs) / len(secs)) if secs else None}, indent=1))

    def planned(self) -> int:
        dreams = len(ARMS) * self.cycles
        evals = 2 * C0_REPEATS + 1 + sum(len(self.eval_cycles(a)) for a in ARMS)
        return 1 + dreams + evals + 1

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

    def run(self, args: list[str], logname: str, env: dict | None = None) -> None:
        logfile = self.logs / logname
        with logfile.open("a") as f:
            f.write(f"\n$ {' '.join(args)}\n")
            f.flush()
            r = subprocess.run(args, stdout=f, stderr=subprocess.STDOUT, env={**os.environ, **(env or {})})
        if r.returncode != 0:
            raise RuntimeError(f"exit {r.returncode}: {' '.join(args[:5])} (see {logfile})")

    # -- names and paths -------------------------------------------------------------------------
    def clone_name(self, role: str = "") -> str:
        return f"{self.kb}_df{role}"

    def graph_db(self, name: str) -> Path:
        return data_dir(name) / f"graph-{tenant_of(name)}.db"

    def snap(self, arm: str, c: int) -> Path:
        return self.snap_dir / ("c00.db" if c == 0 else f"{arm}_c{c:02d}.db")

    def eval_cycles(self, arm: str) -> list[int]:
        if arm == "R2" and not self.smoke:
            return [c for c in R2_EVAL_CYCLES if c <= self.cycles]
        return list(range(1, self.cycles + 1))

    # -- jobs ------------------------------------------------------------------------------------
    def do_c0(self) -> dict:
        base = self.clone_name()
        clone(self.kb, base)
        if self.kb in PRIVATE:
            t0 = time.time()
            self.run([BIN, "rag", "graph", "build", "--kb", base, "--model", MODEL,
                      "--inference-urls", ",".join(self.urls), "--workers", str(WORKERS_PER_URL * len(self.urls)),
                      "--entity-types", KBS[self.kb].entity_types, "--no-relations", "--graph-window", "1",
                      "--reset-graph"], "build.log")
            restore_metadata(self.kb, base)  # --reset-graph drops the document titles `rag eval` uses
            sqlite_copy(self.graph_db(base), self.snap("0", 0))
            source = {"built": True, "seconds": round(time.time() - t0)}
        else:
            e2 = E2_SNAPSHOTS / self.kb / "c00.db"
            if not e2.exists():
                raise RuntimeError(f"no Eval v2 cycle-0 snapshot at {e2}; build it with driver/build.py")
            sqlite_copy(e2, self.snap("0", 0))
            restore_graph(self.snap("0", 0), base)
            source = {"built": False, "from": str(e2)}
        processed = self.processed(base)
        if processed["processed"] or processed["dream_cycles"]:
            raise RuntimeError(f"cycle-0 graph already carries dream state: {processed}")
        self.cards(base, self.snap("0", 0))
        score = graph_score(base, save_to=self.snap("0", 0).with_suffix(".scores.json"))
        return {**source, "score": score}

    def processed(self, name: str) -> dict:
        out = subprocess.run([BIN, "rag", "graph", "processed", "--kb", name, "--json"],
                             capture_output=True, text=True, check=True).stdout
        return json.loads(out[out.index("{"):])

    def cards(self, name: str, snapshot: Path) -> int:
        dest = snapshot.with_suffix(".cards.jsonl")
        with dest.open("w") as f:
            subprocess.run([BIN, "rag", "graph", "cards", "--kb", name], stdout=f, check=True)
        return len(read_jsonl(dest))

    def do_dream(self, arm: str, c: int) -> dict:
        name = self.clone_name(arm)
        clone(self.kb, name)
        restore_graph(self.snap(arm, c - 1) if c > 1 else self.snap("0", 0), name)
        args = [BIN, "rag", "dream", "run", "--kb", name, "--model", MODEL,
                "--inference-urls", ",".join(self.urls), "--workers", str(WORKERS_PER_URL * len(self.urls)),
                "--max-completions", str(COMPLETIONS)]
        if arm == "F":
            args.append("--forget")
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
        work = rep["entities_summary_completed"] + rep["entities_type_completed"] + rep["entities_relations_added"]
        keys = ("chunks_marked", "chunks_consumed_rejected", "chunks_processed_total", "chunks_total",
                "entities_evidence_capped", "entities_skipped_forgotten")
        return {"seconds": round(time.time() - t0), "work": work, "saturated": work == 0, "cards": n_cards,
                "score": score, **{k: rep.get(k) for k in keys}}

    def do_floor_snapshot(self) -> dict:
        """The cycle-0 graph with every entity, relation and link removed, metadata kept (the eval
        preamble reads document titles from it). Recall against it is what the model answers from
        pretraining alone: the floor graph-only recall should be read against."""
        import sqlite3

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

    def do_eval(self, arm: str, c: int, rep: int, snapshot: Path | None = None) -> dict:
        name = self.clone_name("E")
        clone(self.kb, name)
        restore_graph(snapshot or self.snap(arm, c), name)
        tag = eval_tag(self.kb, arm, c, rep)
        stem = tag.replace(":", "_")
        dump = self.dumps / f"{stem}.jsonl"
        dump.unlink(missing_ok=True)  # a retried eval must not append to a partial dump
        questions = KNOWLEDGE_TESTS / KBS[self.kb].questions
        t0 = time.time()
        self.run([BIN, "rag", "eval", "--kb", name, "--questions", str(questions),
                  "--inference-url", self.urls[(c + rep) % len(self.urls)], "--model", MODEL, "-k", "20", "--mode", "graph-only",
                  "--output", str(self.dumps / f"{stem}.md"),
                  "--progress-file", str(self.dumps / f"{stem}.progress.json"),
                  "--dump-jsonl", str(dump), "--run-tag", tag], "eval.log")
        recs = read_jsonl(dump)
        bad = [r["qid"] for r in recs if r["answer"].startswith(GENERATION_FAILURES)]
        if bad:
            raise RuntimeError(f"{len(bad)} generation failures in {dump.name}: {bad[:5]}")
        raw = json.loads(questions.read_text())
        expected = len(raw if isinstance(raw, list) else raw["questions"])
        if len(recs) != expected:
            raise RuntimeError(f"{dump.name} has {len(recs)} records, expected {expected}")
        return {"seconds": round(time.time() - t0), "records": len(recs)}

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
        self.log(f"dream_forget {self.kb} start{' (smoke)' if self.smoke else ''}; binary {BIN}; urls {self.urls}")
        if not score_only:
            self.step("c0", self.do_c0)
            for rep in range(1, C0_REPEATS + 1):
                self.step(f"eval:0:c00:r{rep}", lambda rep=rep: self.do_eval("0", 0, rep))
            # Parametric floor: arm "E0" is the empty graph, evaluated like cycle 0.
            self.step("floor", self.do_floor_snapshot)
            for rep in range(1, C0_REPEATS + 1):
                self.step(f"eval:E0:c00:r{rep}",
                          lambda rep=rep: self.do_eval("E0", 0, rep, self.snap_dir / "empty.db"))
            # Arms interleave cycle by cycle, so a run stopped early still compares R and F at
            # the same depth.
            for c in range(1, self.cycles + 1):
                for arm in ARMS:
                    self.step(f"dream:{arm}:c{c:02d}", lambda arm=arm, c=c: self.do_dream(arm, c))
                    if c in self.eval_cycles(arm):
                        self.step(f"eval:{arm}:c{c:02d}:r1", lambda arm=arm, c=c: self.do_eval(arm, c, 1))
        self.st["steps"].pop("score", None)  # always rescore: both phases skip what they already did
        self.step("score", self.do_score)
        self.log("dream_forget finished")


def main(argv: list[str]) -> None:
    ap = argparse.ArgumentParser(description="DreamRAG forgetting experiment driver")
    ap.add_argument("--kb", required=True)
    ap.add_argument("--cycles", type=int, default=CYCLES)
    ap.add_argument("--smoke", action="store_true", help="cycle 0 plus 2 cycles per arm, separate output dir")
    ap.add_argument("--score", action="store_true", help="only the NLI phase over what exists")
    ap.add_argument("--peers", default=",".join(PEERS),
                    help=f"GPU peers for a public KB (default: all of {sorted(PEERS)}); 'local' for this Mac")
    a = ap.parse_args(argv)
    if not Path(BIN).exists():
        raise SystemExit(f"{BIN} not installed (set KWAAINET_BIN)")
    if a.kb in PRIVATE:
        urls = [LOCAL_URL]
    else:
        urls = [LOCAL_URL if p == "local" else f"p2p://{PEERS[p]}" for p in a.peers.split(",") if p]
    Run(a.kb, urls, a.cycles, a.smoke).main(a.score)


if __name__ == "__main__":
    main(sys.argv[1:])
