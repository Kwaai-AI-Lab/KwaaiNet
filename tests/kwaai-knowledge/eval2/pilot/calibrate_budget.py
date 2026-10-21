#!/usr/bin/env python3
"""Choose the dream token budget B (plan amendment 5) from a stage's shared cycle-0 graphs.

B is aimed so that the forget arm runs out of material mid-run at the calibration stage (Reza,
2026-10-21): about cycle 8 of 16. F's material is roughly one pass over cycle 0's candidates, so

    B ≈ candidates × measured tokens per call / TARGET_CYCLE

and the recommendation is the smallest B across the KBs, so none saturates early. Per KB, on a
throwaway clone `<KB>_cal` restored from `<KB>_p<pct>_c0/snapshots/c00.db`:
  1. `dream run --token-budget 1`: nothing fits, so no LLM call is made and
     `items_deferred_by_budget` is the full candidate count;
  2. one real cycle at `--token-budget MEASURE`: tokens per call at this stage's evidence sizes.

The candidates × mean estimate ignores that consuming one entity's chunks can starve another's, and
that a rejected completion consumes nothing; the cycle where F actually runs out is observed in the
run itself.

    KWAAINET_BIN=~/.cargo/bin/kwaainet-forget-tb .venv/bin/python pilot/calibrate_budget.py --pct 10
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "driver"))
from build import LOCAL_URL, PEERS, clone  # noqa: E402
from common import data_dir, tenant_of  # noqa: E402
from dream_forget import FORGET_KBS, MODEL, OUT_ROOT, PRIVATE, UNCAPPED, WORKERS_PER_URL  # noqa: E402
from run_experiment import restore_graph  # noqa: E402

BIN = os.environ.get("KWAAINET_BIN", str(Path.home() / ".cargo/bin/kwaainet-forget-tb"))
TARGET_CYCLE = 8   # of 16: F exhausts mid-run
MEASURE = 30_000   # tokens for the per-call measurement cycle


def dream(kb: str, urls: list[str], budget: int, log: Path) -> dict:
    name = f"{kb}_cal"
    report = data_dir(name) / f"dream-report-{tenant_of(name)}.json"
    t0 = time.time()
    with log.open("a") as f:
        args = [BIN, "rag", "dream", "run", "--kb", name, "--model", MODEL,
                "--inference-urls", ",".join(urls), "--workers", str(WORKERS_PER_URL * len(urls)),
                "--max-completions", str(UNCAPPED), "--token-budget", str(budget)]
        f.write(f"\n$ {' '.join(args)}\n")
        f.flush()
        subprocess.run(args, stdout=f, stderr=subprocess.STDOUT, check=True)
    if not report.exists() or report.stat().st_mtime < t0:
        raise RuntimeError(f"no fresh dream report for {name}")
    return json.loads(report.read_text())


def calibrate(kb: str, pct: int, urls: list[str]) -> dict:
    c0 = OUT_ROOT / f"{kb}_p{pct}_c0" / "snapshots" / "c00.db"
    if not c0.exists():
        raise SystemExit(f"no shared cycle 0 at {c0}; run dream_forget.py --kb {kb} --pct {pct} --c0-only")
    log = OUT_ROOT / f"{kb}_p{pct}_c0" / "logs" / "calibrate.log"
    name = f"{kb}_cal"
    clone(kb, name)

    restore_graph(c0, name)
    count = dream(kb, urls, 1, log)
    if count["llm_calls"]:
        raise RuntimeError(f"a budget of 1 still made {count['llm_calls']} calls")
    candidates = count["items_deferred_by_budget"]

    restore_graph(c0, name)
    m = dream(kb, urls, MEASURE, log)
    if m["llm_calls_without_usage"] or not m["llm_calls"]:
        raise RuntimeError(f"measurement cycle unusable: {m['llm_calls']} calls, "
                           f"{m['llm_calls_without_usage']} without usage")
    spent = m["llm_prompt_tokens"] + m["llm_completion_tokens"]
    per_call = spent / m["llm_calls"]
    full_pass = candidates * per_call
    return {"kb": kb, "pct": pct, "candidates": candidates, "measure_calls": m["llm_calls"],
            "measure_spent": spent, "tokens_per_call": round(per_call),
            "prompt_per_call": round(m["llm_prompt_tokens"] / m["llm_calls"]),
            "full_pass_tokens": round(full_pass), "budget_for_target": round(full_pass / TARGET_CYCLE)}


def main(argv: list[str]) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--pct", type=int, default=10)
    ap.add_argument("--kbs", default=",".join(k for k in FORGET_KBS if k not in PRIVATE))
    a = ap.parse_args(argv)
    if "--token-budget" not in subprocess.run([BIN, "rag", "dream", "run", "--help"],
                                              capture_output=True, text=True).stdout:
        raise SystemExit(f"{BIN} predates --token-budget (set KWAAINET_BIN)")
    rows = []
    for kb in a.kbs.split(","):
        urls = [LOCAL_URL] if kb in PRIVATE else [f"p2p://{p}" for p in PEERS.values()]
        row = calibrate(kb, a.pct, urls)
        print(json.dumps(row), flush=True)
        rows.append(row)
    rec = min(r["budget_for_target"] for r in rows)
    out = {"target_cycle": TARGET_CYCLE, "rows": rows,
           "recommended_budget": int(round(rec, -3)),
           "binding_kb": min(rows, key=lambda r: r["budget_for_target"])["kb"]}
    path = OUT_ROOT / f"calibration_p{a.pct}.json"
    path.write_text(json.dumps(out, indent=1))
    print(f"recommended B = {out['recommended_budget']} tokens/cycle (binding: {out['binding_kb']}); wrote {path}")


if __name__ == "__main__":
    main(sys.argv[1:])
