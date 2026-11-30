"""Recall drop against memory drop (short-term memory), one panel per corpus, last snapshot."""
import json
import sys

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

W = sys.argv[1]
corpora = sys.argv[2:]
FRACS = ["0.1", "0.25", "0.5", "0.75", "0.9"]
SERIES = [
    ("F-delete", "consolidated", None, "Delete, no graph fallback", "#6b7280", "-."),
    ("F-binary", "consolidated", None, "Withhold (DreamRAG order)", "#c2410c", "-"),
    ("F-binary", "random", None, "Withhold (random)", "#9a3412", ":"),
    ("F-binary", "residual", None, "Withhold (card residual order)", "#ea580c", "--"),
    ("F-graded", "consolidated", 96, "Graded code, 96 bits", "#1d4ed8", "-"),
    ("F-graded", "consolidated", 384, "Graded code, 384 bits", "#1e3a8a", "-"),
    ("F-angular", "consolidated", 96, "Angular bits, mean 96", "#0f766e", "--"),
]
fig, axes = plt.subplots(1, len(corpora), figsize=(6.2 * len(corpora), 4.6), squeeze=False)
for ax, ds in zip(axes[0], corpora):
    rows = json.load(open(f"{W}/{ds}/forget_summary.json"))
    r = rows[-1]
    pts = r["points"]
    for arm, pol, bits, label, col, ls in SERIES:
        xs, ys = [0.0], [0.0]
        for f in FRACS:
            q = [p for p in pts if p["arm"] == f"{arm}|{pol}|{f}" and (bits is None or p["bits"] == bits)][0]
            xs.append(1 - q["memory_stm_ratio"])
            ys.append(q["recall_drop"])
        ax.plot(xs, ys, ls, color=col, lw=2, marker="o", ms=4, label=label)
    ax.plot([0, 1], [0, 1], color="#9ca3af", lw=1, ls=(0, (2, 3)))
    ax.set_xlim(0, 1)
    ax.set_ylim(-0.05, 0.5)
    ax.set_xlabel("Short-term memory dropped (share of chunk bytes)")
    ax.set_ylabel("nDCG@10 drop (share of full)")
    ax.set_title(f"{ds} 1% · {r['snapshot']} · {r['n_chunks']} chunks · full nDCG@10 {r['points'][0]['ndcg@10']:.3f}",
                 fontsize=10)
    ax.grid(color="#e5e7eb", lw=0.8)
    for s in ("top", "right"):
        ax.spines[s].set_visible(False)
axes[0][0].legend(fontsize=8, frameon=False, loc="upper left")
fig.tight_layout()
fig.savefig(f"{W}/forget_curves.png", dpi=150)
print(f"{W}/forget_curves.png")
