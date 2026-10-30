# DreamRAG Forgetting Experiment — consolidation curve under graph-only recall

## Context

DreamRAG models memory consolidation on biological memory (Friston: memory has a metabolic cost):
- the vector store is high-resolution short-term memory (STM);
- the graph is compact long-term memory (LTM);
- dream cycles transfer facts from STM to LTM.

The missing piece is **forgetting**: once facts have been consolidated, the STM trace stops being available.

The experiment has two goals:
1. Measure how answer quality tracks the knowledge archived in the graph when **only the graph is queried**.
2. Test whether forgetting consumed STM costs anything.

**Forgetting is simulated, not destructive.** A chunk is *marked processed*, never deleted, so many runs can share one ingest. The marks live in the graph DB, so restoring a graph snapshot also restores the forgetting state.

The closest prior work is the D6 no-seed graph-only trial (`plans/D6-NoSeed-Dream-plan.md`, driver `eval2/pilot/d6_noseed.py`). In that trial:
- coverage went 0.14 → 0.33, with most of the gain in cycle 1;
- graph score kept rising (42 → 75) while coverage plateaued.

So graph score is the wrong x-axis. This experiment replaces it with gold-fact coverage of the graph, and uses smaller cycles so the early rise has resolution.

## Design

**Corpora:**
- D6, with results kept local only: never committed, never in a PR (see the D6-never-public rule);
- Climate, DeepSea, Legal and Manhattan, using their frozen eval2 nugget gold.

**Pipeline per KB:**
1. **Ingest once.** Reuse the existing KBs and clone each to `<KB>_dfE` (the `D6_s10E` pattern), so the originals are never touched.
2. **Cycle 0 (encoding).** Run `graph build --reset-graph --no-relations --graph-window 1` with no seed YAML and the KB's own entity types. A seed would put coverage into the graph that dreaming didn't produce. This step marks **no** chunks.
3. **Arms**, both using `dream run` with relations (arm B, which gave the larger gain):
   - **R, retain:** dream can see every chunk on every cycle. Marks are recorded but ignored, which gives R's consolidation fraction too.
   - **F, forget:** dream evidence excludes processed chunks.
   - **R′:** a repeat of R from the same c0 snapshot, to measure the noise floor.
4. **Cycles.** Run 16 cycles at `--max-completions 50` (small steps), and snapshot the graph DB after every cycle. The snapshot carries the marks.
5. **Measurement per snapshot** (restore it into the clone, then measure):
   - **x, graph completion = gold-fact coverage.** The fraction of reachable gold nuggets entailed (NLI θ = 0.5, the same scorer as `metrics.py`) by *some* entity card in the graph. This doesn't depend on any query.
   - **y₁, relevance.** eval2 `coverage`: the fraction of nuggets entailed by the retrieved, in-prompt graph cards, taken from `rag eval --mode graph-only -k 20 --dump-jsonl`. For public KBs only, the Claude-judged `p5` and nDCG@20 are secondary measures.
   - **y₂, recall.** eval2 `answer_recall` on the generated answer, from the same eval run.
   - **Logged as well:**
     - consolidation fraction (processed / total chunks);
     - graph score and its per-pillar scores;
     - retrieval efficiency (y₁ ÷ x). By construction y₁ ≤ x, because retrieval can only surface what the graph holds.

**Marking rule.** A chunk becomes processed when a dream completion has consumed it as evidence **and that completion's write was accepted** (it passed the improvement gate). The report also counts chunks that were consumed but rejected.

**Hypotheses:**
- **H1 (consolidation drives recall).** Within each arm, relevance and recall rise monotonically with x. Test: Spearman across snapshots, and a MixedLM with question as the random effect.
- **H2 (forgetting is cheap).** At matched x, F is non-inferior to R on recall. Test: TOST with margin 0.05, using the R vs R′ spread as the noise reference. Also compare the plateau x each arm reaches.
- **Confound to report, not hide.** Evidence is capped at 20 chunks per entity (`dream.rs:run_dream_cycle`, `fetch_limit = ids.len().min(20)`). Under F, processed chunks drop out and the *next* 20 become visible. F could therefore *beat* R on high-mention entities, which would be a result about the cap, not about forgetting. Log the number of capped entities per cycle.

**Plot.** For each KB, x = graph coverage, left y = relevance, right y = recall:
- R solid, F dashed, R′ as a light band;
- points labelled by cycle;
- a faint diagonal y = x on the relevance axis, marking the retrieval ceiling.

A small-multiples page shows all five KBs. Load the `dataviz` skill before writing the plot code.

## Implementation

Work on a fresh branch from `origin/main`, in a worktree. The current tree is `docs/dtgwg-trust-stack-plan` and has uncommitted eval2 edits. The first step copies this plan to `projects/kwaai-knowledge/plans/DreamRAG-Forgetting-plan.md`.

### Rust (`core/crates/kwaai-rag`, `kwaai-cli`)

1. **`graph.rs`: the processed-chunk table.**
   - Add `chunk_processed (chunk_id INTEGER PRIMARY KEY, cycle INTEGER, entity_id INTEGER)` to the graph store's schema batch, next to `entities` / `relations` / `metadata`.
   - Add the methods `mark_chunks_processed(&[i64], cycle, entity_id)`, `processed_chunk_ids() -> HashSet<i64>`, `processed_count()` and `clear_processed()`.
   - It lives in the graph DB, not `meta_store.rs`, so the existing snapshot/restore (copying the graph DB) captures it for free.
2. **`dream.rs: run_dream_cycle` and `DreamConfig`.**
   - Add `forget: bool`. When it is set, filter processed ids out of `node.evidence`, `store.chunks_for_entity(..)` and `fallback_chunks` **before** the 20-chunk cap.
   - Always mark the chunks behind accepted completions, whatever `forget` is set to.
   - Extend `DreamReport` with `chunks_marked`, `chunks_consumed_rejected`, `chunks_processed_total`, `chunks_total` and `entities_evidence_capped`.
   - Leave the relation-integrity pass and the zombie prune alone: they use chunk ids and links, not text, and the chunks still exist.
3. **CLI (`cli.rs` `DreamAction::Run`, `rag_cmd.rs`).**
   - `dream run --forget`.
   - `rag graph processed --kb X [--json] [--clear]`.
   - `rag graph cards --kb X --jsonl`: dumps every entity card through the *same* renderer graph-only retrieval uses (`build_entity_fact_card_min_evidence(.., 1)` from `retriever.rs`), so x and y₁ are measured on identical text.
4. **Regression tests (`kwaai-rag/tests/suite.rs`):**
   - marks persist across a reopen;
   - `forget` excludes marked chunks from evidence, and the cap applies after the filter;
   - `clear_processed` resets the marks;
   - a copied graph DB carries the marks;
   - with `forget=false`, evidence selection is byte-identical to today's.

### Python (`tests/kwaai-knowledge/eval2/`)

5. **`graph_coverage.py`.**
   - Read the cards JSONL and the frozen gold.
   - For each nugget, take the top 30 cards by embedding cosine, then the maximum NLI score from `nli/scorer.py:Scorer` (cached).
   - Write the covered fraction plus the covered-nugget ids, so per-nugget transitions can be analysed.
6. **`pilot/dream_forget.py`.** Modelled on `d6_noseed.py`:
   - resumable `state.json`, plus `progress.json` for telemetry;
   - snapshot copy and restore;
   - `do_dream` gains `--forget`;
   - per snapshot: `graph cards` → `graph_coverage.py` → `rag eval --mode graph-only -k 20 --dump-jsonl` → `metrics.py`;
   - flags `--kb`, `--arm {R,F,R2}`, `--cycles`, `--smoke`.
   - Output goes to `tests/kwaai-knowledge/results/dream_forget/<KB>/`. D6's directory is never staged.
7. **`pilot/dream_forget_analyze.py`.** Computes the H1/H2 statistics (reusing the bootstrap and MixedLM helpers from `d6_noseed_analyze.py` and `analysis/analyze.py`), then writes `report.{md,json}` and the dual-axis plots.

### Run order

1. Smoke test: Manhattan, 2 cycles, all arms.
2. One full KB (Manhattan).
3. Check the plot shape before spending GPU time on the other four.

Before each run:
- Confirm the inference peers over p2p. metro-linux has a **new peer id** since its rebuild; the `CLAUDE.md` table is stale.
- Use about 2 workers per peer.
- Run one heavy local job at a time on the Mac (NLI scoring and local Ollama together risk an OOM).

## Verification

- `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test -p kwaai-rag -p kwaainet`.
- Build the binary, install it, and run `codesign -s - --force ~/.cargo/bin/kwaainet`.
- **Negative cases:**
  - `dream run --forget` on a graph with no marks behaves exactly like R;
  - `graph processed --clear` on an empty table succeeds;
  - restoring the c0 snapshot reports 0 processed.
- **Smoke run on Manhattan, 2 cycles:**
  - F's marks are a superset after cycle 2;
  - F's cycle-2 evidence contains no cycle-1-processed chunk (checked from the dream log);
  - x ≥ y₁ for every snapshot;
  - R and R′ c0 values are identical.
- **Sanity anchor:** D6 graph-only coverage at c0 and c1 should land in the same range as the no-seed trial (≈0.14 → ≈0.33), allowing for the full-book graph.
- Run `/code-review` on `git diff origin/main...` before opening the PR, and log per-question results for every eval run.

## Amendments (2026-10-20, after the Manhattan smoke run)

The smoke run (Manhattan, 2 cycles, arms R/F/R2, default types) passed its
mechanical checks:
- marks are monotone, and each keeps its first cycle;
- cycle 0 carries no marks;
- cycle numbering held;
- F consolidated more distinct chunks than R.

It failed on measurement. Three decisions follow.

1. **Card-support scoring must be calibrated first.**
   - eval2's NLI scorer marks short entity cards as entailing unrelated
     nuggets.
   - On 121 Manhattan card–nugget pairs labelled by Claude
     (`eval2/calib/card_support.py`), NLI ≥ 0.5 had **1.5% precision**, and
     none of the 52 in-prompt cards it counted supported its nugget.
   - Graph-only relevance, and x as defined above, cannot be used as they
     are.
   - The leading candidate is NLI behind a lexical-overlap gate. It caught
     both true pairs, but two positives cannot choose a scorer. Recalibrate
     on graphs built with curated ontologies, where supported pairs are
     common, and add answer–nugget pairs: the empty-graph floor scored
     0.135 recall on mostly abstaining answers.
   - The llama3.1:8b judge is ruled out (0.5% precision).
2. **Parametric floor.**
   - Each KB also runs an empty-graph eval, arm `E0`: the cycle-0 graph with
     every entity and link removed and its metadata kept.
   - Recall is read against that floor. The 8B model answers famous corpora
     from pretraining when cards are thin.
3. **Curated ontologies (#248).**
   - With the default types, Manhattan's gold (documents, events,
     arguments) is unrepresentable, so the plateau of x would measure the
     schema, not consolidation.
   - Every cycle-0 graph is rebuilt with its KB's curated ontology.
   - The corpora are Manhattan_v3, Legal, NIST and Astrophysics (complete
     ontologies), plus D6 locally. DeepSea and Climate are dropped: their
     ontologies are stubs.
   - Gold for NIST, Astrophysics and Manhattan_v3 must be frozen first.

Also from the smoke run: 50 completions per cycle take 42–51 s on one GPU
peer, and a graph-only eval of 20 questions takes 35–53 s.
4. **Staged at 1% → 10% → 100% of each corpus.**
   - Each stage is a full end-to-end pass, run before the next is scaled
     up. `dream_forget.py --pct {1,10,100}` writes to
     `results/dream_forget/<KB>_p<pct>/`, and its clones are named
     `<KB>_df<pct>{,R,F,R2,E}`.
   - Cycle 0 is always built by the driver and never reused from Eval v2.
     The steps are `graph schema select` from the ontology library, then
     `graph build --chunk-ids <slice> --no-relations --graph-window 1
     --reset-graph` at `KWAAI_EXTRACTION_TEMPERATURE=0`. The build header
     must name the chosen ontology.
   - The 1% and 10% stages may score against draft (`_verified`) gold. The
     100% stage refuses to run without frozen gold.

### The slice (2026-10-20, during implementation)

The slice is **the first `pct`% of every document** in reading order,
rounded up, so that every document contributes even at 1%. It is not one
prefix of the whole KB. Slice gold keeps the nuggets that have a gold
passage inside the slice; the questions are those with at least one
reachable such nugget.

The first design took a single prefix of the KB sorted by `(doc_name,
chunk_index)`. At 1%, that prefix falls inside the alphabetically first
document. Questions kept, single prefix → per-document prefix:

| KB | 1% | 10% | 100% |
|---|---|---|---|
| Manhattan_v3 | 2 → 10 | 4 → 10 | 14 |
| Legal | 3 → 13 | 9 → 19 | 20 |
| NIST | 4 → 12 | 9 → 19 | 19 |
| Astrophysics | 3 → 10 | 4 → 16 | 17 |
| D6 (one document) | 10 | 31 | 40 |

**Gold is concentrated in document openings.** For example, 22 of
Manhattan_v3's 37 reachable nuggets have a gold passage in the first 1%
of their document. NotebookLM's answers, which the gold is drafted from,
lean on introductions. So the 10% stage already asks nearly every
question, and coverage of the openings will dominate x at every stage.
Read a stage-to-stage rise in x with this in mind: it is not evidence of
consolidation over the whole corpus.

5. **Dream cycles are equal units of computation (2026-10-21).**
   - The completion cap made a cycle an unequal unit. A completion carries 1
     to 20 evidence chunks, so its cost varies. The cap is a ceiling, so at 1%
     F spent nothing from cycle 3 while R kept working.
   - The unit is now **dream-LLM tokens**, prompt plus generated, taken from
     each response's `usage`. Tokens are hardware-independent. For a dense 8B
     model both kinds cost about 2 × parameters FLOPs per token.
   - Each cycle gets a **fixed budget B** (`dream run --token-budget B`).
     Completions stop being scheduled once the tokens spent, plus those in
     flight, plus the next call's estimate would pass B.
     - The estimate is the cycle's measured mean per call once one has
       returned.
     - Live on NIST 1% through metro-linux: a 20,000-token budget spent
       19,937 tokens over 30 calls.
     - The first, static-estimate version stopped at 16,566 tokens.
   - Reza's two decisions:
     - **(a) Unspendable budget is left unspent.** F's curve ends early on the
       token axis, and the compute it saves is itself a result. Forced replay
       from long-term memory is a possible later arm.
     - **B is fixed across stages**, as sleep does not lengthen after a busier
       day. 1% / 10% / 100% then become ratios of experience to sleep: the
       budget exceeds the need at 1%, and pressure appears as the slice grows.
   - The analysis axis becomes cumulative dream tokens, not cycle index.
   - The driver's `--token-budget` runs write to `results/dream_forget/<KB>_p<pct>_b<B>/`.
   - A response without `usage` fails a budgeted step, because the cycle's
     compute would be estimated rather than measured.
   - B is not yet chosen. It must leave the 10% stage unsaturated through 16
     cycles. The live test measured about 660 tokens per call on NIST 1%,
     with 74 candidate work items at cycle 0.
   - Later: document sampling strategies (Reza, 2026-10-21).
   - **B = 40,000** (Reza, 2026-10-24), from `pilot/calibrate_budget.py`. The 10%
     stage ran it on Manhattan_v3, D6, Legal and NIST (2026-10-25). F ran out of
     material at cycles 3 / 5 / 7 / 8, earlier than the calibration predicted
     (5 / 8 / 13 / 23).

6. **Recall is measured three ways (Reza, 2026-10-26).**
   - Graph-only recall cannot tell whether forgetting costs anything the
     chunks would still have supplied. Each eval now has three views:
     1. **graph-only**: entity cards only, as before. Evaluated every cycle.
     2. **graph+unforgotten**: the cards, plus hybrid retrieval over the
        slice's chunks less those this graph marks consolidated
        (`chunk_processed`).
     3. **graph+all**: the cards, plus hybrid retrieval over every chunk in
        the slice.
   - "Unforgotten" uses each graph's own marks, in every arm. R and R2 mark
     chunks just as F does; they only do not hide them from their own dreams.
     So for F the view is what it can still see, and for R and R2 it is what
     they would have released. R's "nothing forgotten" case is view 3.
   - "All" means the slice, not the KB. At 100% the two coincide.
   - At cycle 0 and on the empty graph nothing is consolidated, so views 2
     and 3 are the same, and only view 3 is run. On the empty graph, view 3
     is chunk retrieval alone, a reference point that does not depend on the
     graph.
   - Views 2 and 3 run where a snapshot is kept: c00, then c01, c02, c04, c08
     and c16 for each arm. Finished runs gain them by re-running the driver;
     no dream is repeated.
   - Code:
     - `rag eval --mode graph+chunks` takes the graph-only cards (k) and the
       hybrid chunks (k/2), alternating card and chunk. The prompt's
       best-at-both-ends ordering then puts the best card first and the best
       chunk last.
     - At k = 20 this is about 20k of the 24k-character budget. In the
       Manhattan_v3 F_c16 smoke test, nothing was dropped.
     - `--chunk-ids FILE` restricts retrieval to the listed chunks, and
       `--exclude-consolidated` withholds marked ones.
     - Both halves of hybrid retrieval search the whole corpus and are then
       filtered, so the ranking is exactly that of a store holding only the
       allowed chunks.
     - Only `--mode vector` and `--mode graph+chunks` accept the filter. Any
       other mode reaches chunks by other paths and is refused.
   - All three stages run at B = 40k:
     - **1%:** cycle 0 is rebuilt with the fixed extraction. The earlier 1%
       runs used pre-fix cycle-0 graphs, which linked 9–38% of chunks.
     - **10%:** re-evaluated in place.
     - **100%:** Legal and D6 only, the two KBs with frozen gold.

7. **A chunk is consolidated only when the graph answers it (Reza, 2026-10-27).**
   - At 10%, withholding the chunks the graph had marked cost recall the graph
     did not recover. NIST, graph + unforgotten chunks, c00 → c16: R 0.88 →
     0.38, F 0.88 → 0.29. Graph + all chunks stayed at 0.84–0.93. A mark meant
     only that an accepted completion had read the chunk, which is not what
     forgetting assumes.
   - The capture check (`kwaai-rag/src/capture.rs`, `dream run --capture-check
     [SHARE]`) runs before marking, on each chunk an accepted completion read
     that is not yet marked:
     1. The model writes up to three short question/answer pairs from the
        chunk, at temperature 0. They are cached per chunk (`chunk_capture`)
        and reused when the chunk is checked again. A pair whose question
        already contains every word of its answer is dropped.
     2. Each question goes to `retrieve_graph_only` (8 cards), the path the
        graph-only eval uses.
     3. A second call answers each question from those cards alone, or null.
        It never sees the reference answers.
     4. The code, not the model, compares each answer with the reference:
        every number must appear, plus at least half the content words. An 8B
        judge asked "is this supported?" over-accepts on entity cards
        (`project_nli_graph_card_false_positives`).
     5. The chunk is marked when the share of probes answered reaches SHARE
        (default 1.0). A chunk with no probes is marked. A chunk whose call
        failed is not, and the failure is a cycle error.
   - The check's tokens are metered apart from B and reported as
     `capture_*_tokens`. B keeps buying the same dreaming with the check on or
     off. The check's cost is a separate result, not hidden inside B.
   - It runs in every arm, because every arm marks.
   - Driver: `--capture-check [SHARE]` with `--token-budget`. The run goes in
     `<KB>_p<pct>_b<B>_cap<SHARE>/`, with clones `<KB>_df<pct>C<arm>`. It reuses
     the stage's cycle 0 and can run beside the unchecked run. The binary is
     `KWAAINET_BIN=~/.cargo/bin/kwaainet-capture` until `kwaainet-forget` is
     rebuilt.
   - Smoke test: Manhattan_v3, 10%, F, cycle 1, one peer.
     - 29 chunks were judged; 3 were marked and 26 kept. Without the check,
       F marks about 26 of 56 at cycle 1.
     - 34 of 86 probes were answered.
     - The check cost 39.9k tokens over 58 calls. The dreaming itself cost
       31.3k. The check roughly doubles a cycle's compute.
   - Result, 10% slice, B = 40k, threshold 1.0 (2026-10-28). The check
     consolidates almost nothing in either corpus:

     | 10%, arm F, c16 | kept, no check | recall | kept, check | recall |
     |---|---|---|---|---|
     | NIST  | 29 / 399 | 0.29 | 392 / 399 | 0.82 |
     | Legal |  4 / 377 | 0.76 | 372 / 377 | 0.82 |

     The graph answered 15–25% of probes in both. The check removes NIST's
     loss, but it also refuses Legal, where forgetting cost nothing; it does not
     tell the corpora apart. It cost 35–107k tokens per cycle, outside B.

8. **A mark is per (chunk, entity) (Reza, 2026-10-28).**
   - Why: extracting a fact from a chunk does not exhaust it. Under the
     per-chunk mark, the first accepted completion for *any* entity that read a
     chunk consolidated it (`chunk_processed`, one row per chunk). Under
     `--forget` the chunk was then withheld from every other entity it
     mentions, so F starved its own dreaming, not only its eval. That may be
     why F's graph never beat R's.
   - Now:
     - A completion marks each (chunk, entity) pair it read
       (`chunk_entity_processed`).
     - A chunk is consolidated only when every live entity linked to it is
       marked. A chunk linked to no entity is never consolidated. Its cycle is
       the latest of those marks.
     - `--forget` withholds from an entity only the chunks marked for that
       entity. A chunk read for one entity stays open to the others.
     - `--exclude-consolidated`, `processed_count` and the report's
       `chunks_marked` / `chunks_processed_total` count consolidated chunks.
       `chunk_entity_marks` counts new pairs.
     - Merging an alias drops its marks rather than passing them to the
       canonical entity, whose card has not read those chunks. A pruned entity
       no longer holds a chunk back.
     - The capture check still judges a chunk, once per cycle, and a verdict
       marks every unmarked pair of that chunk read that cycle.
   - Graphs dreamed under the old scheme carry `chunk_processed` rows, which
     are no longer read. Runs before this amendment are not comparable on
     marks and are kept under their own binary (`kwaainet-forget`).
   - Result, NIST 10%, B = 40k (2026-10-29; driver `--pair-marks`, run in
     `NIST_p10_b40000_pairs/`, binary `kwaainet-pairs`). Nothing is forgotten:
     one chunk of 399 is consolidated by c16 in every arm.

     | NIST 10%, arm F, c16 | graph only | graph + unforgotten | kept |
     |---|---|---|---|
     | per-chunk marks          | 0.19 | 0.29 |  29 / 399 |
     | per-pair marks           | 0.31 | 0.86 | 398 / 399 |
     | per-chunk, capture check | 0.27 | 0.82 | 392 / 399 |

     - A chunk links a median of 12 live entities (max 36). By c16, F had read
       a median 23% of a chunk's entities, R 8%. Only 26 chunks were within
       three entities of consolidation.
     - F no longer starves: 533 entities read and 1,395 pair marks, against
       R's 326 and 717.
     - Graph-only recall does not separate the arms (F 0.31, R 0.22, R2 0.28;
       R and R2 differ by up to 0.25 at matched cycles).
     - Read with amendment 7: two different tests of "the graph holds this
       chunk" both say almost no chunk is safe to forget at B = 40k.
     - Legal (stopped at c14) and Manhattan_v3 were stopped in favour of
       amendment 9. D6 was paused at c01 when swap filled the disk.

   Next steps, not started:

   - **Count facts, not probes.** Extract every claim a chunk makes, not three,
     and consolidate the chunk only when each claim is in the graph. That is
     the real coverage test. It costs about a second extraction pass per
     chunk, so it should be sampled first: on a few hundred chunks, how many
     claims a chunk holds and what share the graph holds after 16 cycles.
     Amendment 9 is that sample.
   - **Separate the two exclusions.** Withholding a chunk from dreaming saves
     effort; withholding it from retrieval saves storage and is what loses
     recall. One mark decides both today. Give each its own test and arm, so
     that a chunk can stop being dreamed over long before it can be forgotten.

9. **Fact audit: what the graph loses from a chunk, and why (Reza, 2026-10-29).**
   - Why: amendments 7 and 8 both say the graph does not yet hold a chunk, but
     neither says what it is missing. Two remedies are on the table, and they
     answer different failures:
     - **A better forgetting rule**, if the graph holds most of a chunk's facts
       and the rule is merely too strict or too coarse.
     - **Richer relations**, the predicate stored as a vector
       (`PredicateAsVector-research.md`, PR #249), if the facts are relational
       and are lost because a closed predicate list cannot express them.
     The audit measures which, before either is built. It is the "count facts,
     not probes" step of amendment 8, run as a sample.
   - Sample: 100 chunks from each of the NIST and Legal 10% slices (both
     public), drawn uniformly with seed 0 from slice chunks linked to at least
     one entity in c00. Graphs: c00 (before dreaming) and the per-pair c16
     snapshots of R and F (`<KB>_p10_b40000_pairs/snapshots/`). Legal's
     per-pair run was finished to c16 for this.
   - Steps, per chunk:
     1. **Facts.** Split the chunk into at most 12 atomic facts: one claim
        each, standing alone, with its numbers and qualifiers. Each fact also
        carries its subject, its object (another named thing, or none), a
        predicate phrase, and the ontology's declared predicate that expresses
        it, or "none". Extracted once and cached, so every graph is judged on
        the same facts.
        - Extractor: Claude, through `claude.py`, which refuses any KB off the
          public allowlist. Python cannot reach the peers (only the Rust CLI
          resolves `p2p://`), and a local llama3.1:8b smoke run repeated one
          sentence eleven times in a chunk and forced loose fits such as "may
          identify" → `detects`.
     2. **Coverage.** Candidate cards for a fact: the cards of the chunk's
        linked entities in that graph, plus the fact's BM25 and embedding top
        8 over every card (`graph_coverage.shortlist`, standing in for
        graph-only retrieval). Three judges:
        - **lexical** (primary): the capture check's rule, ported from
          `capture::answer_matches` and tested on its cases. Every number of
          the fact and half its content words appear in one card.
        - **nli+lex**: NLI entailment ≥ 0.9 and content overlap ≥ 0.3 on the
          same card, the best candidate in `calib/card_support`.
        - **nli**: entailment ≥ THETA. It over-accepts on cards
          (`project_nli_graph_card_false_positives`); for comparison only.
     3. **Where it is held.** Two refinements of the primary judge, added
        after the smoke run (3 NIST chunks) found dreaming copying chunk
        sentences verbatim onto cards of entities they are not about: a
        technique's description on a publication's card, Resource
        Development's description on a control's.
        - **on_named:** held by the card of an entity the fact names (subject
          or object matched to a linked entity by name or alias). This is the
          card graph-only retrieval would show for a question about it.
        - **verbatim:** the holding card shares a run of 12 words with the
          chunk.
        In the smoke run, F_c16 held 96% of 23 facts lexically, 95% of those
        verbatim, and only 17% on a named entity's card.
     4. **Cause**, for each fact the primary judge misses and, separately, for
        each fact not held on a named card, in this order:
        - **(c) Not reached.** No entity the fact names (or, naming none, no
          entity of the chunk) has a (chunk, entity) mark: dreaming never read
          the chunk for it.
        - **(a) Predicate gap.** Relational, and no declared predicate
          expresses it. Planned as "a relation extracted with its predicate
          coerced or rejected", read from `original_predicate` and the
          coercion residue. That cannot be read: the ontology has no fallback
          predicate, so the build dropped every unfitting relation without
          trace, and no relation in the NIST graph carries
          `original_predicate`. The extractor's verdict in step 1 is the
          measure instead.
        - **(b) Not relational.** The fact relates no two named things: a
          requirement, number, condition or definition.
        - **(d) Other.** Relational, expressible, reached, and still not held.
        The cross-tab of the three flags is reported too, so the order hides
        nothing.
   - Outputs, per KB and graph (`<run>/fact_audit/report.json`, per-fact
     `verdicts_<graph>.jsonl`):
     - Facts per chunk, the share of relational facts, and the share of those
       no declared predicate expresses.
     - The share held, per judge, and on a named card; the verbatim share.
     - Chunks whose held share reaches 0.5, 0.8 and 1.0: how many chunks a
       fact-based rule could forget at each threshold.
     - Causes, for misses and for facts not on a named card.
     - A 30-fact hand check (`check_<graph>.md`): is each fact real and
       atomic, and does the judge agree with a reader?
   - How the result decides:
     - **(a) dominant:** the vector-predicate experiment is motivated, and the
       (a) facts are its test set. Its open objection, polarity, is checked on
       those facts first.
     - **(b) dominant:** richer relations will not help much. Cards need to
       carry the chunk's non-relational claims (facts or passages), or such
       chunks are never forgotten.
     - **(c) dominant:** a budget problem. More cycles or a larger B, not a
       new representation.
     - **Held, but not on a named card:** the facts are in the graph under
       the wrong entities. Neither remedy addresses this; the dream's write
       path (which card a completion writes to) does.
     - **A usable threshold** (a share of chunks held at ≥ 0.8 on named cards,
       with no recall cost on the unforgotten view): the fact-based rule
       replaces the per-pair rule as the forgetting test, and the forgetting
       stage is rerun under it.
   - Cost: no dreaming. 100 Claude calls per KB, plus local embedding and NLI.
   - Code: `eval2/pilot/fact_audit.py` (`facts`, `score`, `check`), reading
     the snapshots directly; tests in `eval2/test_fact_audit.py`. No change to
     the Rust crates.
