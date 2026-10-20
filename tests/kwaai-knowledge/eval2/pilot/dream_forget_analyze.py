#!/usr/bin/env python3
"""Analyse dream_forget.py runs: graph coverage (x) against retrieval coverage and answer recall.

    .venv/bin/python pilot/dream_forget_analyze.py                 # every KB under results/dream_forget/
    .venv/bin/python pilot/dream_forget_analyze.py Manhattan D6

Writes results/dream_forget/report.{json,md} and plot.html (self-contained SVG small multiples, one
panel per KB). Relevance and recall are both proportions of the same gold nuggets, so they share
one 0-1 axis rather than a second y-scale.

Hypotheses (plans/DreamRAG-Forgetting-plan.md):
  H1  within an arm, relevance and recall rise with graph coverage: Spearman over snapshots, and a
      MixedLM  y ~ x  with a random intercept per question.
  H2  forgetting is cheap: in  y ~ x + forget  (R and F pooled, random intercept per question) the
      forget coefficient's 90% CI lies inside +-MARGIN (TOST at alpha 0.05).
The R vs R2 gap at shared cycles is reported as the noise floor H2's margin should be read against.
"""
from __future__ import annotations

import html
import json
import statistics as st
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from common import RESULTS, read_jsonl  # noqa: E402
from d6_noseed_analyze import paired_delta, spearman  # noqa: E402

ROOT = RESULTS.parent / "dream_forget"
MARGIN = 0.05
MEASURES = {"coverage": "relevance", "answer_recall": "recall"}


def parse_tag(tag: str) -> tuple[str, int, int]:
    """'Manhattan_df:F:c03:r1:graph-only' -> ('F', 3, 1); cycle-0 rows have arm '0'."""
    _, arm, c, r, _ = tag.split(":")
    return arm, int(c[1:]), int(r[1:])


def snapshot_name(arm: str, c: int) -> str:
    return "c00" if c == 0 else f"{arm}_c{c:02d}"


def load_kb(kb: str) -> dict:
    d = ROOT / kb
    cov = {r["snapshot"]: r for r in read_jsonl(d / "graph_coverage.jsonl")} if (d / "graph_coverage.jsonl").exists() else {}
    rows = read_jsonl(d / "metrics.jsonl") if (d / "metrics.jsonl").exists() else []
    by: dict[tuple, dict[str, dict]] = {}
    for r in rows:
        arm, c, rep = parse_tag(r["run_tag"])
        by.setdefault((arm, c, rep), {})[r["qid"]] = r
    dreams = {}
    for p in (d / "snapshots").glob("*.dream.json"):
        dreams[p.name.removesuffix(".dream.json")] = json.loads(p.read_text())
    return {"coverage": cov, "rows": by, "dreams": dreams}


def graph_x(cov: dict) -> float:
    """Graph coverage averaged per question, as metrics.py averages relevance and recall.

    graph_coverage.py also reports the nugget-pooled share; the two differ when questions have
    different nugget counts, and only the per-question mean keeps relevance <= x on the plot."""
    byq = cov.get("by_question") or {}
    return st.mean(byq.values()) if byq else cov["coverage"]


def per_q(rows: dict[str, dict], measure: str) -> dict[str, float]:
    return {q: v[measure] for q, v in rows.items() if v.get(measure) is not None}


def points(kb_data: dict, arm: str) -> list[dict]:
    """One point per evaluated snapshot of `arm` (cycle 0 shared), replicate 1."""
    out = []
    keys = sorted({(a, c) for a, c, rep in kb_data["rows"] if rep == 1 and (a == arm or (c == 0 and a == "0"))},
                  key=lambda k: k[1])
    for a, c in keys:
        snap = snapshot_name(a, c)
        cov = kb_data["coverage"].get(snap)
        rows = kb_data["rows"][(a, c, 1)]
        if cov is None or not rows:
            continue
        dream = kb_data["dreams"].get(snap, {})
        pt = {"arm": arm, "cycle": c, "x": graph_x(cov), "x_pooled": cov["coverage"], "n_q": len(rows),
              "processed_frac": (dream["chunks_processed_total"] / dream["chunks_total"])
              if dream.get("chunks_total") else 0.0}
        for m, label in MEASURES.items():
            vals = list(per_q(rows, m).values())
            pt[label] = st.mean(vals) if vals else None
        out.append(pt)
    return out


def long_rows(kb_data: dict, arms: tuple[str, ...], c0_arms: tuple[str, ...] | None = None) -> list[dict]:
    """Question-level rows for the mixed models: x is the snapshot's graph coverage.

    Cycle 0 is entered once per arm in `c0_arms` (default: every arm). The pooled H2 model passes
    ("R",): duplicating identical cycle-0 rows under both arms pulls the forget term toward zero
    and narrows its CI, biasing TOST toward "equivalent"."""
    out = []
    for (a, c, rep), rows in kb_data["rows"].items():
        if rep != 1 or a == "E0":  # the empty-graph floor is a reference, not a snapshot
            continue
        snap = snapshot_name(a, c)
        cov = kb_data["coverage"].get(snap)
        if cov is None:
            continue
        # Cycle 0 belongs to every arm: duplicate it so each arm's curve starts at the same point.
        for arm in ((c0_arms or arms) if c == 0 else (a,)):
            if arm not in arms:
                continue
            for q, r in rows.items():
                out.append({"arm": arm, "forget": int(arm == "F"), "x": graph_x(cov), "q": q,
                            **{lab: r.get(m) for m, lab in MEASURES.items()}})
    return out


def mixedlm(rows: list[dict], y: str, formula_rhs: str, term: str) -> dict | None:
    import pandas as pd
    import statsmodels.formula.api as smf

    df = pd.DataFrame([r for r in rows if r.get(y) is not None])
    if len(df) < 10 or df["q"].nunique() < 3:
        return None
    try:
        fit = smf.mixedlm(f"{y} ~ {formula_rhs}", df, groups=df["q"]).fit(reml=True)
    except Exception as e:  # noqa: BLE001  singular fits are a result to report, not a crash
        return {"error": repr(e)}
    lo90, hi90 = fit.conf_int(alpha=0.10).loc[term]
    lo95, hi95 = fit.conf_int(alpha=0.05).loc[term]
    return {"coef": round(float(fit.params[term]), 4), "p": round(float(fit.pvalues[term]), 4),
            "ci95": [round(float(lo95), 4), round(float(hi95), 4)],
            "ci90": [round(float(lo90), 4), round(float(hi90), 4)], "n": len(df)}


def analyse(kb: str) -> dict:
    data = load_kb(kb)
    curves = {arm: points(data, arm) for arm in ("R", "F", "R2")}
    res: dict = {"kb": kb, "curves": curves, "h1": {}, "h2": {}, "noise": {}}
    for arm in ("R", "F"):
        pts = curves[arm]
        lr = long_rows(data, (arm,))
        res["h1"][arm] = {lab: {"spearman": spearman([p["x"] for p in pts if p[lab] is not None],
                                                     [p[lab] for p in pts if p[lab] is not None]),
                                "mixedlm_slope": mixedlm(lr, lab, "x", "x")}
                          for lab in MEASURES.values()}
    lr = long_rows(data, ("R", "F"), c0_arms=("R",))
    for lab in MEASURES.values():
        fit = mixedlm(lr, lab, "x + forget", "forget")
        if fit and "ci90" in fit:
            fit["equivalent_within_margin"] = -MARGIN < fit["ci90"][0] and fit["ci90"][1] < MARGIN
        res["h2"][lab] = fit
    res["h2"]["plateau_x"] = {arm: max((p["x"] for p in curves[arm]), default=None) for arm in ("R", "F")}
    shared = sorted({c for a, c, rep in data["rows"] if a == "R2" and rep == 1})
    for lab, m in ((lab, m) for m, lab in MEASURES.items()):
        deltas = [paired_delta(per_q(data["rows"].get(("R", c, 1), {}), m),
                               per_q(data["rows"].get(("R2", c, 1), {}), m)) for c in shared]
        deltas = [d for d in deltas if d]
        res["noise"][lab] = {"cycles": shared, "mean_abs_delta": round(st.mean(abs(d["mean"]) for d in deltas), 4)
                             if deltas else None}
    floor = [v for r in (1, 2) for v in per_q(data["rows"].get(("E0", 0, r), {}), "answer_recall").values()]
    res["recall_floor"] = st.mean(floor) if floor else None
    c0 = [per_q(data["rows"].get(("0", 0, r), {}), "answer_recall") for r in (1, 2)]
    res["noise"]["c0_retest_recall"] = paired_delta(*c0)
    return res


# -- plot ------------------------------------------------------------------------------------------
STYLE = """
:root { --surface-1:#fcfcfb; --text-primary:#0b0b0b; --text-secondary:#52514e; --grid:#e4e3df;
        --s1:#2a78d6; --s2:#eb6834; color-scheme: light; }
@media (prefers-color-scheme: dark) { :root:not([data-theme="light"]) {
        --surface-1:#1a1a19; --text-primary:#f0efec; --text-secondary:#c3c2b7; --grid:#3a3a37;
        --s1:#3987e5; --s2:#d95926; color-scheme: dark; } }
:root[data-theme="dark"] { --surface-1:#1a1a19; --text-primary:#f0efec; --text-secondary:#c3c2b7;
        --grid:#3a3a37; --s1:#3987e5; --s2:#d95926; color-scheme: dark; }
body { background: var(--surface-1); color: var(--text-primary); margin: 0; padding: 16px;
       font: 14px/1.4 system-ui, -apple-system, sans-serif; }
h1 { font-size: 20px; margin: 0 0 4px; } p.sub { color: var(--text-secondary); margin: 0 0 16px; max-width: 70ch; }
.grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(min(100%, 420px), 1fr)); gap: 24px; }
figure { margin: 0; } figcaption { font-weight: 600; margin-bottom: 4px; }
svg { width: 100%; height: auto; overflow: visible; }
.axis text, .lab { fill: var(--text-secondary); font-size: 11px; }
.axis line, .gridline { stroke: var(--grid); stroke-width: 1; }
.ceiling { stroke: var(--text-secondary); stroke-width: 1; stroke-dasharray: 2 4; opacity: .6; }
.legend { display: flex; flex-wrap: wrap; gap: 16px; color: var(--text-secondary); margin-bottom: 12px; }
.legend svg { width: 28px; height: 10px; vertical-align: middle; margin-right: 4px; }
circle:hover { stroke-width: 4; }
table { border-collapse: collapse; margin-top: 8px; font-size: 12px; }
td, th { padding: 2px 8px; text-align: right; border-bottom: 1px solid var(--grid); }
details { margin-top: 8px; color: var(--text-secondary); }
"""
DASH = {"R": "", "F": "6 4", "R2": "1 3"}
WIDTH = {"R": 2, "F": 2, "R2": 1.5}


def panel(kb: str, res: dict) -> str:
    W, H, L, B, T, Rm = 420, 300, 40, 34, 10, 10
    pw, ph = W - L - Rm, H - T - B
    xs = [p["x"] for arm in res["curves"].values() for p in arm] or [1.0]
    xmax = min(1.0, max(0.1, max(xs) * 1.1))

    def sx(v): return L + pw * v / xmax
    def sy(v): return T + ph * (1 - v)

    parts = [f'<svg viewBox="0 0 {W} {H}" role="img" aria-label="{html.escape(kb)}: relevance and recall against graph coverage">']
    for v in (0, .25, .5, .75, 1):
        parts.append(f'<line class="gridline" x1="{L}" x2="{L + pw}" y1="{sy(v):.1f}" y2="{sy(v):.1f}"/>'
                     f'<text class="lab" x="{L - 6}" y="{sy(v) + 4:.1f}" text-anchor="end">{v:g}</text>')
    step = 0.1 if xmax <= 0.6 else 0.2
    v = 0.0
    while v <= xmax + 1e-9:
        parts.append(f'<text class="lab" x="{sx(v):.1f}" y="{T + ph + 16}" text-anchor="middle">{v:.1f}</text>')
        v += step
    parts.append(f'<text class="lab" x="{L + pw / 2}" y="{H - 2}" text-anchor="middle">graph coverage (gold facts in graph)</text>')
    if res.get("recall_floor") is not None:
        f = res["recall_floor"]
        parts.append(f'<line x1="{L}" x2="{L + pw}" y1="{sy(f):.1f}" y2="{sy(f):.1f}" stroke="var(--s2)" '
                     f'stroke-width="1" stroke-dasharray="2 3" opacity=".8"><title>recall with an empty graph '
                     f'(pretraining only): {f:.3f}</title></line>')
    # Retrieval can only surface what the graph holds: relevance <= x.
    parts.append(f'<line class="ceiling" x1="{sx(0)}" y1="{sy(0)}" x2="{sx(xmax):.1f}" y2="{sy(xmax):.1f}"/>')
    for arm in ("R2", "F", "R"):
        pts = res["curves"][arm]
        for lab, var in (("relevance", "--s1"), ("recall", "--s2")):
            ps = [p for p in pts if p[lab] is not None]
            if len(ps) >= 2:
                d = " ".join(f"{sx(p['x']):.1f},{sy(p[lab]):.1f}" for p in ps)
                parts.append(f'<polyline fill="none" stroke="var({var})" stroke-width="{WIDTH[arm]}" '
                             f'stroke-dasharray="{DASH[arm]}" stroke-linejoin="round" points="{d}"/>')
            if arm == "R2":
                continue
            for p in ps:
                tip = (f"{arm} cycle {p['cycle']}: graph coverage {p['x']:.3f}, {lab} {p[lab]:.3f}, "
                       f"chunks processed {100 * p['processed_frac']:.0f}%")
                parts.append(f'<circle cx="{sx(p["x"]):.1f}" cy="{sy(p[lab]):.1f}" r="4" fill="var({var})" '
                             f'stroke="var(--surface-1)" stroke-width="2"><title>{html.escape(tip)}</title></circle>')
    parts.append("</svg>")
    rows = "".join(
        f"<tr><td>{p['arm']}</td><td>{p['cycle']}</td><td>{p['x']:.3f}</td>"
        f"<td>{p['relevance']:.3f}</td><td>{p['recall']:.3f}</td><td>{100 * p['processed_frac']:.0f}%</td></tr>"
        for arm in ("R", "F", "R2") for p in res["curves"][arm] if p["relevance"] is not None)
    table = ("<details><summary>Data table</summary><table><tr><th>arm</th><th>cycle</th><th>graph cov.</th>"
             f"<th>relevance</th><th>recall</th><th>processed</th></tr>{rows}</table></details>")
    return f"<figure><figcaption>{html.escape(kb)}</figcaption>{''.join(parts)}{table}</figure>"


def legend() -> str:
    def swatch(var, dash, w=2):
        return (f'<svg viewBox="0 0 28 10"><line x1="0" x2="28" y1="5" y2="5" stroke="var({var})" '
                f'stroke-width="{w}" stroke-dasharray="{dash}"/></svg>')
    return ('<div class="legend">'
            f'<span>{swatch("--s1", "")}relevance (retrieved-card coverage)</span>'
            f'<span>{swatch("--s2", "")}recall (answer)</span>'
            f'<span>{swatch("--text-secondary", DASH["R"])}R retain</span>'
            f'<span>{swatch("--text-secondary", DASH["F"])}F forget</span>'
            f'<span>{swatch("--text-secondary", DASH["R2"], 1.5)}R2 repeat</span>'
            f'<span>{swatch("--text-secondary", "2 4", 1)}ceiling y = x</span>'
            f'<span>{swatch("--s2", "2 3", 1)}recall floor (empty graph)</span></div>')


def write_html(results: list[dict]) -> str:
    panels = "".join(panel(r["kb"], r) for r in results)
    return (f"<!doctype html><html><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'>"
            f"<title>DreamRAG Forgetting</title><style>{STYLE}</style></head><body>"
            "<h1>Graph coverage vs relevance and recall</h1>"
            "<p class='sub'>Graph-only retrieval. Each point is a dream-cycle snapshot; x is the share of gold "
            "facts some entity card entails. Relevance cannot exceed the dotted ceiling.</p>"
            f"{legend()}<div class='grid'>{panels}</div></body></html>")


def write_md(results: list[dict]) -> str:
    out = ["# DreamRAG forgetting — results", ""]
    for r in results:
        out += [f"## {r['kb']}", "", "| arm | measure | Spearman(x, y) | MixedLM slope (95% CI) |", "|---|---|---|---|"]
        for arm, h in r["h1"].items():
            for lab, v in h.items():
                s = v["mixedlm_slope"]
                ci = f"{s['coef']} ({s['ci95'][0]}, {s['ci95'][1]})" if s and "coef" in s else (s or {}).get("error", "—")
                out.append(f"| {arm} | {lab} | {v['spearman']} | {ci} |")
        out += ["", f"H2 (forget − retain at matched x, margin ±{MARGIN}):", ""]
        for lab in MEASURES.values():
            f = r["h2"].get(lab)
            if f and "coef" in f:
                out.append(f"- {lab}: {f['coef']} (90% CI {f['ci90'][0]}, {f['ci90'][1]}) → "
                           f"{'equivalent' if f['equivalent_within_margin'] else 'not shown equivalent'}")
            else:
                out.append(f"- {lab}: {f}")
        out += [f"- recall floor (empty graph, pretraining only): {r.get('recall_floor')}",
                f"- plateau x: {r['h2']['plateau_x']}", f"- noise (R vs R2): {r['noise']}", ""]
    return "\n".join(out)


def main(argv: list[str]) -> None:
    kbs = argv or sorted(p.name for p in ROOT.iterdir()
                         if (p / "metrics.jsonl").exists() and not p.name.endswith("_smoke"))
    if not kbs:
        raise SystemExit(f"nothing to analyse under {ROOT}")
    results = [analyse(kb) for kb in kbs]
    (ROOT / "report.json").write_text(json.dumps(results, indent=1))
    (ROOT / "report.md").write_text(write_md(results))
    (ROOT / "plot.html").write_text(write_html(results))
    print(f"wrote {ROOT / 'report.md'} and {ROOT / 'plot.html'} for {', '.join(kbs)}")


if __name__ == "__main__":
    main(sys.argv[1:])
