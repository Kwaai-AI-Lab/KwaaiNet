# MoDE: Mixture of Decentralized Experts — Research Plan

*Progressive, coarse-to-fine routing over the KwaaiNet P2P fabric.*

**Status:** draft research plan, 2026-12-04. Not a development plan: this document
says what we want to learn and how we will know. A development plan follows only
if the first gate (E0) passes.

**Owner of go/no-go decisions:** Reza.

---

## 1 The idea in one paragraph

Instead of routing each request once to the right expert, route it
**progressively**: make a coarse, fast decision from a short prefix of the
request's embedding, get a cheap first answer from a nearby expert, and spend
slower, more distant compute only on whatever that first answer leaves
uncertain. The answer gets better over time, and each step costs more than the
last. We call this **MoDE (Mixture of Decentralized Experts)**: a loosely coupled
mixture of experts built for a peer-to-peer network, where peers are heterogeneous, come and go, are reached over links of
very different latency, and are not equally trusted.

It carries the coarse-to-fine result of the PX "Semantic Attitude" work
(`~/Source/PX/polar_nn/paper/semantic_attitude.md`) over from document search
to expert selection and inference.

## 2 Where this comes from

### 2.1 PX findings this plan builds on

From the Semantic Attitude second draft (2026-11-30). Six BEIR corpora, three
encoders, deterministic Rust implementation:

| Finding | Number | What it suggests for routing |
|---|---|---|
| A 64-coordinate prefix in a corpus-fitted PCA frame, used alone | keeps **81%** of full nDCG@10 (66–91%) | A coarse route from a 64-d prefix is usually right, but not always |
| The same prefix used as a 500-document shortlist, re-ranked at full dimension | keeps **≥99.1%** on all 18 corpus–model pairs, at **~17%** of full-scan arithmetic | Coarse shortlist plus fine re-rank costs almost nothing in quality |
| A PCA frame fitted on *other* corpora (held out) | **73.1%** at k = 64, against 80.8% for the corpus's own frame | Peers must share a frame. A shipped frame works but costs something |
| Exact prefix pruning with the LEMP/FEXIPRO bound | reads **28–52%** of the work (median 39%) | Exact bounds give about 2×, not an order of magnitude |
| Graded forgetting: 384-bit codes in the PCA frame | keeps **94%** of nDCG@10 at 1.6% of float32 memory | An expert's profile could be advertised as a tiny code over the DHT |
| A pole-first frame | puts more of each vector's length in the prefix but **cannot change a ranking** | Measure ranking changes, not energy captured |
| NLI re-check of the top 10 (polarity) | opposite-pole share of hits **12.5% → 0.1%**, ~0.4 s per query on CPU | A slow verification stage can remove a class of error that the fast stage cannot see |

From the earlier PX HNN work:

- **Progressive angular precision** (`polar_nn/PHASE_5_PROGRESSIVE_RUNNER.md`)
  refines with confidence gating: 4 → 8 → 16 bits, stopping once softmax
  confidence exceeds a threshold. It worked, but its savings shrank in practice.
  The estimate was **2.19×**; the measured time saved was **~11%**, at a 0.5%
  accuracy cost. The doc puts the speedup at "modest (~10–20%)", because
  quantization did not map onto hardware savings.
- **The HNN layers themselves** (`WHY_NOT_FASTER.md`, at the PX repo root) ran
  **1.25× slower** than plain Cartesian layers, because every forward pass pays
  angle-to-Cartesian conversion overhead.

**Lesson:** the gap between estimated and measured speedup is the risk.
Count wall-clock time and every overhead of the coarse stage, not FLOPs saved.

### 2.2 KwaaiNet findings this plan builds on

- Sharded inference across the Mac mini, metro-win and metro-linux works.
  Mistral Small 24B runs at 4.6 tok/s after #304 (last-node sampling).
  Measured round trips are about 23 ms to metro-linux (#304) and about 28 ms to
  metro-win (the pre-#304 baseline). After #304, the hops cost 41 ms (Mac),
  106–109 ms (metro-win) and 60–61 ms (metro-linux) per token.
- Per-token, per-layer expert dispatch across the WAN would cost roughly
  (layers × RTT) per token. That rules out serving a datacentre-style MoE
  (for example Qwen4-35B-A3B) by placing its experts on remote peers. This plan
  does not attempt that. See §8.
- A Hivemind-style MoE scaffold once existed as an unused placeholder crate.
  It was removed in December 2026 and is in git history if a starting point
  is wanted.
- Hivemind-over-unary DHT records are already the discovery mechanism for
  blocks. Expert profiles could be advertised the same way.
- kwaai-trust provides peer identity and reputation. No other system in the
  related work has this, and it is what makes trust-weighted routing testable.

### 2.3 Related work to position against

These citations are not yet checked; verify each before anything is circulated.

- **Distributed MoE over a DHT:** Learning@home / Hivemind DMoE (Ryabinin &
  Gusev, NeurIPS 2020). Petals (Borzunov et al., 2023) for sharded inference.
- **Coarse routing to whole expert models:** c-BTM (Gururangan et al., 2023),
  Branch-Train-MiX (Sukhbaatar et al., 2024), DiPaCo (Douillard et al., 2024).
- **Cascades and deferral:** FrugalGPT (Chen, Zaharia & Zou, 2023), RouteLLM
  (Ong et al., 2024).
- **Adaptive computation inside one model:** CALM early exit (Schuster et al.,
  NeurIPS 2022), MatFormer nested sub-models (Devvrit et al., 2023).
- **Draft then verify:** speculative decoding (Leviathan et al., 2023; Chen et
  al., 2023).
- **Coarse-to-fine retrieval:** the Matryoshka funnel (Kusupati et al.,
  NeurIPS 2022), plus the prefix-bound and probabilistic search work cited in
  the PX paper §2.

**On the name:** the acronym MoDE is already used in the MoE literature, for
Mixture-of-Distilled-Experts (AAAI-24), Modular Domain Experts (2024) and
Mixture-of-Denoising Experts (2024). Write it out in full at first use in any
public text. Modular Domain Experts is the one to distinguish ourselves from,
because it also uses per-domain experts. From its abstract, it adapts one model
with modular domain experts that live in one place, so nothing is decentralized
and routing is not progressive. Read the paper and confirm this before relying on it.

**What is new here, if it works:** one progressive framework in which three
things grow together, each step reaching further:
1. how precise the routing signal is (prefix length)
2. how much model capacity is used (small local model → larger sharded model)
3. how far away in the network the expert is (same machine → LAN → relay/WAN)

Cascades vary capacity only. Matryoshka varies precision only. Distributed MoE
varies location only, and routes at full precision once. The hypothesis is that
on a P2P network these three costs are correlated, so they can be aligned:
coarse means cheap, and cheap means near.

## 3 The MoDE routing model

```
 request ──► embed (local) ──► 64-d prefix in shared frame F
                                   │
            Stage 0  coarse route  │  match against expert profile codes (DHT)
                                   ▼  → shortlist of experts + routing margin
            Stage 1  fast answer   │  nearest/cheapest shortlisted expert answers
                                   ▼  → answer A1 + confidence c1
                    c1 ≥ τ1 and margin ≥ μ ? ──yes──► return A1 (done)
                                   │ no
            Stage 2  refine        │  full-dimension re-rank of the shortlist;
                                   ▼  dispatch to stronger / farther experts
                                      → verify, edit, or replace A1
                    c2 ≥ τ2 or budget spent ? ──► return A2 (anytime: A1 already shown)
```

Points where this differs from a standard MoE router:

- **The routing decision is a sequence, not a gate.** Each stage narrows the
  shortlist with more precision and more cost.
- **Stage 0 can say "uncertain" before any inference runs.** The margin
  between the top expert candidates on the prefix is a geometric confidence
  signal, available in microseconds.
- **Stage 1 output is useful on its own.** The user sees an answer early. Stage
  2 improves or corrects it, giving an anytime quality curve.
- **The refinement operator is text-level**: verify (NLI), edit, or replace.
  Experts need not share a tokenizer or architecture, which is what keeps the
  coupling loose. Token-level speculative verification is an optional special
  case when two experts do share a tokenizer.
- **Stage 2 doubles as verification.** A second, independent, trusted expert
  checking a cheap answer is also a defence against a bad or adversarial Stage
  1 expert.

## 4 Research questions and hypotheses

Each hypothesis states what would falsify it.

**RQ1 — Is a prefix a good routing signal?**
Does a 64-d prefix of the query in a shared frame pick the right expert?
- *H1:* Expert-selection recall@3 from a 64-d prefix is at least 90% of
  recall@3 from the full embedding. A 64-d prefix shortlist re-ranked at full
  dimension matches full-dimension routing.
- *Falsified if* prefix recall@3 is below 80% of full-dimension recall on the
  public corpora, or the re-ranked shortlist loses more than 2 points.

**RQ2 — Can peers share a frame?**
Every peer must project into the same frame F. A frame fitted on one peer's
data will not suit another's.
- *H2:* A frame fitted on held-out corpora and shipped as a versioned protocol
  parameter loses at most 10 points of routing recall relative to a
  frame fitted on all experts' data.
- *Falsified if* the held-out frame loses more than that. In that case, frame
  negotiation or a learned adaptor (Matryoshka-Adaptor) becomes its own problem.

**RQ3 — What tells us the coarse answer is good enough?**
Candidate signals, cheapest first:
1. Stage 0 routing margin (before inference)
2. Stage 1 token entropy or log-probability
3. Self-consistency over two samples
4. An NLI check of A1 against retrieved evidence
- *H3:* Some signal costing less than 20% of a Stage 2 call identifies, at a
  95% precision target, at least half of the requests where A1 is already as
  good as A2.
- *Falsified if* no signal beats escalating at random.
- *Known difficulty:* confidences from different models are not on one scale.
  Calibration per expert is part of the question.

**RQ4 — What should refinement do with the coarse answer?**
Options: replace A1, verify A1 (NLI against evidence), or edit A1 (the stronger
expert gets A1 plus the question).
- *H4:* Edit-or-verify reaches the quality of replace at lower cost, because
  most of A1 survives.
- *Falsified if* edit or verify is worse than replace at equal cost.

**RQ5 — Does progressive routing hide network latency?**
- *H5:* On the three-machine fabric, time to first useful answer (TTFUA) is
  at least 3× better than always sending to the strongest expert. Final
  quality is within 2 points of always-strongest, and average cost is lower.
- *Falsified if* coarse-stage overhead (embedding, DHT lookup, the extra
  round trip) eats the gain. This is the PX failure mode (2.19× estimated, ~11% measured), so measure it in
  wall-clock time.

**RQ6 — Robustness to churn and to bad experts.**
- *H6a (churn):* Removing the top-ranked expert mid-run costs less quality under
  progressive routing than under single-shot routing, because the shortlist
  already holds a fallback.
- *H6b (trust):* When one expert is poisoned (it answers fluently and wrongly),
  Stage 2 verification by a trusted expert, with routing weighted by
  reputation, reduces wrong final answers by at least 80% relative to no
  verification.

**RQ7 — Expert profiles as tiny codes.**
- *H7:* An expert advertised by a ≤384-bit graded code of its domain (for
  example the centroid and principal directions of its KB) routes as well as
  one advertised by its full-precision centroid.
  This makes profiles cheap to publish in DHT records.

## 5 Experiments

Run in order. Each experiment is cheap relative to the next and gates it.

### E0 — Offline routing study (no inference, no network)

- **Experts** are domains, so routing has a ground truth: a query's source
  domain is the right expert.
  - **Primary:** the six PX BEIR corpora (3,722 judged queries), reusing the PX
    Rust pipeline and frames.
  - **Secondary:** the six public KwaaiNet KBs (Astrophysics, Climate, DeepSea,
    Legal, Manhattan, NIST), 20 questions each in `eval_questions_v2.json`. That
    is 120 questions: enough for a smoke test, too few for claims.
    These files are not on `main` yet. Commit them before E0 so the study can be
    reproduced from the repo.
- **Profiles:** centroid; top-r PCA directions; 384-bit graded code (RQ7).
- **Measure:**
  - routing recall@1 and @3 at prefix lengths k ∈ {16, 32, 64, 128, full}
  - corpus frame vs held-out frame vs random rotation (control)
  - margin as a predictor of routing error (AUC)
- **Answers:** RQ1, RQ2, RQ7, and the Stage 0 part of RQ3.
- **Gate G0 (Reza):** H1 holds with a held-out frame (H2), so go to E1.
  If it fails, the coarse stage needs a learned router and the plan changes.
- **Never use D6 here.** It must not appear in any public artefact.

### E1 — Cascade quality on one machine (inference, no network)

- **Stage 1 expert:** a small model with the domain KB (local Llama 8B class).
  **Stage 2 expert:** a stronger model (Mistral Small 24B, run whole on
  metro-linux to remove network effects).
- **Data:** public KB eval questions, scored with the existing eval2 nugget
  judge (`tests/kwaai-knowledge/eval2`). Write the scoring pre-registration
  before the run, as eval2 did with `prereg.md`.
- **Measure:**
  - quality of A1 and A2, and of each refinement operator (RQ4)
  - each RQ3 signal's precision and recall at deciding "A1 suffices"
  - the escalation-rate versus quality curve
- **Gate G1:** H3 holds for at least one signal costing less than 20% of a
  Stage 2 call.

### E2 — MoDE on the fabric

- **Machines:** Mac mini (client plus Stage 1), metro-win and metro-linux
  (Stage 2 experts, and the sharded 24B chain as the strongest expert).
  All traffic goes over the KwaaiNet p2p relay. No direct IP.
- **Measure:**
  - TTFUA and time to final answer
  - the anytime quality curve
  - bytes on the wire
  - an itemised wall-clock breakdown of the coarse stage (embed, DHT lookup,
    dial)
- **Compare against:** always-strongest; always-nearest; single-shot
  full-dimension routing.
- **Answers:** RQ5.
- **Gate G2:** H5 holds, so a development plan is justified.

### E3 — Churn and adversarial experts

- **Churn:** kill a top-ranked expert mid-run, on a schedule.
- **Adversarial:** poison one expert: answers that are fluent but wrong, plus
  confident wrong answers aimed at gaming the RQ3 signals.
- **Compare:** routing weighted by kwaai-trust reputation versus unweighted.
- **Answers:** RQ6.

## 6 Metrics

| Metric | Definition |
|---|---|
| Routing recall@k | Fraction of queries whose correct expert is in the top k |
| Routing margin | Score gap between the top-1 and top-2 experts at a prefix length |
| Answer quality | eval2 nugget recall/precision, using the existing judge |
| TTFUA | Wall-clock time from request to an answer scoring at least the A1 floor |
| Time to final | Wall-clock time to the last refinement |
| Escalation rate | Fraction of requests that reach Stage 2 |
| Cost | Wall-clock time and tokens per stage; bytes over the network |
| Wrong-final rate | Fraction of final answers contradicting gold nuggets (E3) |

Log per-question results for every run, not just aggregates.

## 7 Risks and known negative results to respect

- **Overhead eats the gain (PX progressive runner, HNN layers).** The coarse stage adds an embedding, a DHT
  lookup and possibly a dial. Measure them; do not assume they are free.
- **Bounds are loose (PX §5.3).** Do not expect exact pruning of the expert
  shortlist to give more than about 2×.
- **Energy is not ranking (PX pole-first control).** A frame that puts more
  length in the prefix can still route no better. Judge by recall, never by
  variance explained.
- **Confidence does not transfer across models.** One model's high confidence
  is not another's. Calibration may need per-expert thresholds, and so per-expert
  calibration data.
- **Small KB eval sets.** 120 questions cannot carry claims. BEIR is the primary
  data for E0. E1 needs either more KB questions or a public QA set.
- **Cold dials.** The first dial to a relay-only peer has failed before ("peer
  not found in DHT", relay at capacity). E2 must separate cold-start latency
  from steady state, or warm the connections first.
- **Mac memory.** The Mac mini has hung three times under load. In E1 and E2 it
  runs one heavy job: the Stage 1 expert or the client, not both plus builds.

## 8 Out of scope

- Per-token, per-layer dispatch of a pretrained MoE's experts across peers
  (serving Qwen4-35B-A3B this way). The latency arithmetic in §2.2 rules it out.
  It is a separate question whether a node that holds a whole MoE could use
  progressive routing internally.
- Training new experts or a new MoE. E0–E3 use existing models and KBs.
- Any change to the production routing in `shard_cmd.rs` before G2.

## 9 Outputs

- E0 results as a short report beside this plan, with the PX pipeline commit
  recorded for reproducibility.
- After G2: a development plan (`MoDE-dev-plan.md`) covering the
  expert-profile DHT record, the frame as a versioned protocol parameter, the
  MoDE client, and the eval harness.
- If E0–E3 hold: a paper. It extends Semantic Attitude from retrieval to
  routing, with the trust results (RQ6) as the part no one else can run.

## 10 Open decisions for Reza

1. Whether E0 runs in the PX repo (reusing its Rust pipeline) or in KwaaiNet.
2. Whether E1's Stage 2 expert is Mistral Small 24B or a different model.
3. Whether to grow the public KB question sets before E1, or use a public QA
   benchmark instead.
