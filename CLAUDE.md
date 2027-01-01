# KwaaiNet — Claude Code Instructions

## Working charter (read at the start of every session)

[`CHARTER.md`](CHARTER.md) holds the principles for how sessions work with the
maintainer: verify before claiming, fresh state before acting, one thread at a
time, and the rest, each with the incident that earned it. This file keeps the
mechanics. When a session ends with "wrap up", fold its lessons into the charter
and write a hand-off under `projects/kwaai-platform/plans/`. Hand-offs and lessons
from private work never go in this repository (see the charter's "Closing" step).

## PR Triage (run at the start of every session)

Reza is responsible for merging all community pull requests. At the start of each conversation,
run `gh pr list` and surface any open PRs. If there are open PRs, call them out clearly so the
backlog doesn't grow silently.

```bash
gh pr list
```

Flag any PR that has been open longer than 7 days as overdue.

---

## Before opening a PR

The author's side of the review below. Verifying that the new code works is not a
review of the diff, and a branch is not ready to propose until these are done.

**Negative variants in the end-to-end scenarios.** Every command also runs with its
state file missing (no PID file, no `start-args.json`), and every signal test also
signals the process *group* — Ctrl-C on a foreground node is a group signal,
`kill <pid>` is not.

**A clean environment for anything that touches start-up.** A change to config
defaults, first-run paths, migrations or what `start` does before the node is up is
tested from nothing: a fresh `KWAAINET_HOME` with no config file, no identity key, no
`run/` state. A developer's long-lived `~/.kwaainet` already holds every key and
file the code goes looking for, so it cannot show what a new install sees.

**A fresh-context review of the whole diff against the base** — `git diff
origin/main...`, not the last commit's delta. Use `/code-review`, or a subagent that
has not seen the work: the context that wrote the code carries its assumptions into
reading it. Fix what it finds first.

CI's own list still applies on top: `cargo fmt --all --check`, `cargo clippy
--all-targets -- -D warnings`, `cargo test -p kwaainet`.

---

## Reviewing PRs

Lessons from the 2026-09-08/09 pass over 20 open PRs, where the entire review went
stale before it could be acted on.

**Don't review against a stale head.** This is the one that invalidated everything
else. Check the head SHA immediately before reviewing, and check it again before
acting on the review — posting, merging, or telling anyone a finding stands. Between
those two moments a contributor can rewrite the branch, and a fast one will. Findings
against a head that has moved are not "mostly still true"; they are unverified, and
the only honest thing to say about them is that they need re-checking.

```bash
gh pr view <n> --json headRefOid --jq .headRefOid   # before, and again after
```

The same applies to the working tree: confirm `git branch --show-current` is what you
expect before reading or editing files. Review subagents have twice left this repo's
main working tree on a PR branch, and once discarded an uncommitted edit doing it.

**Merge the churn first, then review.** Reviewing 18 PRs and *then* merging two of
them invalidated the whole pass: #191 alone deleted 9,779 lines across 66 files and
forced a rebase across the queue. Land the big structural merges, let everything
rebase onto the settled base, and review against that. Never review against a base
you are about to change.

**Anchor findings to symbols, not line numbers.** `service.rs:1653` dies on the next
rebase; `service.rs → dispatch_local, the RoutedRequest::Unary arm` survives one.
Name the function or type and quote the line; use the number only as a hint. This is
the same rot `scripts/check_memory_integrity.py` exists to catch in docs — review
comments have no such checker.

**Record the head SHA in every review.** Open with ``reviewed at `<sha>` `` so
staleness is self-evident to both sides and anyone can diff forward to see what the
fixes touched. Without it there is no way to tell a resolved finding from a moved one.

**Post incrementally.** Seventeen reviews in one batch guarantees a fast contributor
starts fixing the first PR while you are still reviewing the last.

**Verify findings before relaying them, and make the verification fail loudly.**
`grep -c ... || echo 0` cannot distinguish "not present" from "the command didn't
run" — that masked a `fatal:` twice in one session and nearly retracted a correct
finding. Drop the `|| echo 0`, check exit status, and confirm the negative case is
really negative.

**zsh eats `:c` in `$var:path`.** `git show "$ref:core/..."` silently loses the `:c`
and errors with `unknown revision`. Always brace and quote separately:

```bash
git show "${ref}":"${path}"
```

**Never read a ref through `FETCH_HEAD`.** Any later `git fetch` — including a bare
`git fetch origin` in an unrelated command — silently repoints it. Reading a PR
through a stale `FETCH_HEAD` returns `main`'s content under the PR's name, which
looks like a real contradiction rather than a mistake. Pin the SHA once and reuse
the literal:

```bash
H=$(gh pr view <n> --json headRefOid --jq .headRefOid)   # not FETCH_HEAD
git show "${H}":"${path}"
```

This is the third trap of the same shape (with `:c` above and `|| echo 0`): a probe
that fails or reads the wrong thing, and reports it as an ordinary negative.

## Merging PRs

**Cap a pass at five PRs.** Rule 8 of
[`docs/REVIEW_INTEGRITY_RETROSPECTIVE.md`](docs/REVIEW_INTEGRITY_RETROSPECTIVE.md)
proposes "no more than about five PRs per review batch"; this adopts that number and
applies it to merging too, so the repository states one cap rather than two. When the
queue is longer, take five, run `cargo check --workspace --all-targets` on `main`, and
stop — the rest waits for the next session, against a base that has settled.

This is the quantity missing from *Merge the churn first, then review* above: that
rule says to land the churn before reviewing, but not how much to take at once. A
corollary follows from the same evidence — **do not open a review you cannot finish
and act on in the same session**, because care per item fell as volume rose
(retrospective §3.5).

**Four checks before each merge**, in this order:

1. **The head still matches the API** — `gh pr view <n> --json headRefOid`. A
   contributor can push between your review and your merge, and often does.
2. **git and the GitHub API agree on the file count** — diff against
   `git merge-base <head> origin/main`. Disagreement means the scope is not what
   either of you thinks it is.
3. **`MERGEABLE/CLEAN`.** This is the gate, not a proxy for one: `MERGEABLE`
   means no conflict, `CLEAN` means CI is green. `UNSTABLE` is CI still running or
   failed; `UNKNOWN` is GitHub recomputing after an earlier merge — wait it out
   rather than treating it as a refusal.
4. **Nothing is stacked on the branch** if you intend to delete it.

**Do not require the PR to be rebased onto the current `main`.** An earlier version
of this rule demanded `merge-base == origin/main`; it stopped three mergeable PRs
dead, and as written it forces a rebase and a full CI re-run after *every* merge.
Being behind `main` is normal and GitHub merges it correctly.

What being behind *does* mean is that CI validated the branch against an older
`main`, so a **semantic** conflict — two PRs that each compile alone and break
together — is possible where a textual one is not. Note how far behind each merge
was, and **run `cargo check --workspace --all-targets` on `main` after a batch**.
Ten PRs merged this way on 9-11 September produced none, but the check is what
makes that a fact rather than an assumption.

**Expect the queue to conflict as you go.** PRs touching one hot file — `service.rs`
in the September queue — will conflict with each other the moment the first lands,
and no merge order avoids it. Merge one at a time, re-check state between, and hand
conflicts back to the author rather than resolving them yourself.

**Squash merging breaks stacked branches in a way git cannot see.** A stacked PR
carries its base's original commits; the base lands on `main` as one new SHA, so
none of them is an ancestor of `main` and git reports a conflict over content that
is already there. The fix is to retarget and drop what has landed
(`git rebase --onto origin/main <last-landed-sha>`), never to merge `main` in.

**When GitHub itself treats the PRs as a stack, merging the base also rebases the
child, and that rebase drops merge commits**, along with any fix made inside one. After #351 merged, #354's approved
head was replaced by one that no longer compiled. Treat the child's new head as
unreviewed: compare it with the approved head and wait for its CI before merging.

**`gh pr merge` refuses anything GitHub treats as a stack**, as does the plain REST
merge endpoint. Use the asynchronous endpoint and poll the returned UUID:

```bash
gh api -X PUT "repos/Kwaai-AI-Lab/KwaaiNet/pulls/<n>/merge-async" \
  -f merge_method=squash -f merge_action=direct_merge \
  -f commit_title="…(#<n>)" -f commit_message="…" -f sha=<FULL 40-CHAR SHA>
gh api "repos/Kwaai-AI-Lab/KwaaiNet/pulls/<n>/merge-async/<uuid>"
```

It requires the **full 40-character SHA**. A short SHA fails with
`"Pull request head branch was modified"`, which reads like the branch moved when it
has not — check the head before retrying.

**Do not delete a branch other PRs are stacked on.** GitHub retargets the dependent
PR to `main` on merge, which is what keeps the stack alive.

**Record findings you did not block on in the squash message**, so they live in the
history rather than only in a PR comment.

---

## Workspace

Rust workspace root: `core/`. Build the CLI binary:

```bash
cd core && cargo build -p kwaainet --release
cp core/target/release/kwaainet ~/.cargo/bin/kwaainet
codesign -s - --force ~/.cargo/bin/kwaainet  # macOS 26+ required
```

Run all tests: `cd core && cargo test`

---

## Moving a node to another machine

A `git clone` brings the code. It does not bring the node: the identity
key, the config, the systemd units and the GitHub identity all live
outside the repo, and each one fails silently when it is left behind.

```bash
bash scripts/portability/inventory.sh      # what state does this box hold?
bash scripts/portability/github-setup.sh   # clone AND push access (--apply)
bash scripts/portability/verify.sh         # did the move work?
bash scripts/portability/handoff.sh --out BRIEF.md   # brief for the next move
```

Full playbook: [docs/PORTABILITY.md](docs/PORTABILITY.md). Tooling:
[scripts/portability/README.md](scripts/portability/README.md).

---

## Project map

| Project | Crates | CLI files | Docs |
|---------|--------|-----------|------|
| **kwaai-trust** | kwaai-trust, kwaai-wasm | identity.rs, reputation.rs, reputation_cmd.rs | `projects/kwaai-trust/` |
| **kwaai-network** | kwaai-p2p, kwaai-p2p-daemon (control-socket protocol), kwaai-hivemind-dht, kwaai-rpc | p2p_cmd.rs, node.rs | `projects/kwaai-network/` |
| **kwaai-compute** | kwaai-inference | shard_cmd.rs, block_rpc.rs | `projects/kwaai-compute/` |
| **kwaai-storage** | kwaai-storage | vpk.rs | `projects/kwaai-storage/` |
| **kwaai-knowledge** | kwaai-rag, kwaai-provenance | rag_cmd.rs, rag_api.rs | `projects/kwaai-knowledge/` |
| **kwaai-platform** | kwaainet, kwaai-cli, kwaai-config, kwaai-daemon, summit-server | main.rs, commands.rs, supervisor.rs, updater.rs | `projects/kwaai-platform/` |

**For domain work, see `projects/{project}/CLAUDE.md`** — each contains: scope, crate ownership, infrastructure details, build commands, current state, key files, and do-not list.

Per-crate shortcuts also exist: `core/crates/{crate}/CLAUDE.md` points back to the project.

**Outside this repository:** the website and marketing automations live in
[`Kwaai-AI-Lab/kwaai-brand`](https://github.com/Kwaai-AI-Lab/kwaai-brand)
(private; local workspace `~/Source/kwaai-brand`, with its own CLAUDE.md). Work
on the site or campaigns goes there, not under `projects/`.

---

## Readable renderings of docs

`.md` is the source of truth; `.docx` is for reading. When a readable copy of a
tracked document is wanted, render it to **`rendered/`, mirroring the source
path** — `docs/FOO.md` becomes `rendered/docs/FOO.docx`.

```bash
pandoc docs/FOO.md -o rendered/docs/FOO.docx --toc --toc-depth=3
```

`rendered/` is gitignored. These are build outputs, never committed and never
the thing to edit — a fix goes in the `.md` and the rendering is regenerated.

**No `.docx` is tracked.** A binary snapshot cannot be reviewed in a diff and
goes stale silently: `DreamRAG-doc.docx` had drifted to 36% of its `.md`'s word
count, missing two whole sections, and `WHITEPAPER.docx` still asserted security
properties the `.md` no longer claims. If someone wants a Word copy, regenerate
it into `rendered/`. The one thing that may legitimately be tracked is a pandoc
*reference template* — a `.docx` that is an input to a build, not an output of
one.

## Tests

`tests/{project}/` — integration and evaluation scripts per domain.
Most active: `tests/kwaai-knowledge/` — D6 eval, entity extraction experiments, family tree.
