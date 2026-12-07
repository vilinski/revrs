---
name: revrs
description: Run a multi-agent review of a branch, PR, plan or document with revrs, then fix what it finds and re-review. Use when asked to "revrs this", review a change with several models, or loop review-fix until clean.
---
# revrs

revrs is a black box: you write the review context to disk, it runs reviewers and returns findings.
It runs no git command. You do.

## 1. Open a round

```bash
revrs config | jq '{profiles: [.profiles[] | {name, description}], tasks: .paths.tasks}'
```

Reuse an existing task id when `tasks` shows one for this subject (same PR url or branch); otherwise
pick one (`pr-123`, `feat-oauth`). Round names are ordered and descriptive: `01-initial`, `02-after-fix`.

```bash
paths=$(revrs new --task <id> --round <round>)
scope=$(jq -r .scope <<<"$paths"); goal=$(jq -r .goal <<<"$paths")
```

Write `$scope`: what is under review and the exact command that produces the diff (pin commits with
`git rev-parse`, e.g. `git diff <base-sha>...<head-sha>`), plus anything explicitly out of scope.
Optionally write `$goal` (what the change is for) and files under `$(jq -r .context <<<"$paths")`.
Do not paste earlier findings into the scope — revrs injects prior rounds itself.

Run the project's tests and linter before the round and make sure they pass: every reviewer is told
they did, and is told not to report what a compiler or linter would catch.

## 2. Run

```bash
revrs --task <id> --round <round> --profile <p> --format compact --fail-on major \
  > /tmp/revrs-<id>-<round>.json 2> /tmp/revrs-<id>-<round>.log
echo "exit=$?"
```

A review takes minutes; run it in the background if your harness allows and read the log only if it
fails. Pick the profile from `git diff --shortstat` and the paths touched, since revrs never looks at
the diff itself: `focused` for a small change (a file or two, tens of lines), `comprehensive` for a
first pass over anything larger, `final` to confirm fixes (major and above only, with a lens that checks each fix against its defect). When the change sits
in one area the default roster covers thinly, pass `--lenses` with the lenses from `revrs config` that
match what was touched — one agent, no cross-source boost, a fraction of the cost. Exit `0` clean at the gate, `1` findings, `2` tool error, `3` nothing at the gate but a reviewer degraded (partial) — read
the last log line.

## 3. Read the report

**Look at `degraded` before anything else, whatever the exit code.** If it is not empty, a reviewer
did not report: the run is not evidence of a clean change, so stop and say which reviewer failed.

**A reviewer stopped by a limit is the one exception.** `degraded_detail` gives each degraded agent's
`executor` and `reason`. When every degraded agent runs on an executor other than `claude` and its
reason says rate limited or usage limit, the peer was lost to quota, not to the change: rerun the same
scope with `--profile claude-only`. Open the next round (`revrs new`), copy the failed round's `input/`
into it, and run it.

- **Nobody is watching** — you run headless (`claude -p`, CI, a schedule), inside the loop of section 5,
  or you were told to go on without asking: rerun at once. Say in one line of the report which executor
  was out, until when (the reason quotes the reset time when the CLI gave one), and that the rerun had
  no second vendor.
- **Otherwise a person is there:** ask before you rerun. The choices are `--profile claude-only` now,
  the partial review as it is, or a wait until the reset time.

Until that reset time, open every new round with `--profile claude-only` the same way, asked or not as
above, instead of letting the peer fail again. When the reason gives no reset time, this holds for the
rerun only: the next round tries the peer again. A later session finds the limit in the task's newest
round that ran a non-claude agent, not simply the last round, since a claude-only round has none:
`sources.agents[]` in that round's `findings.json` carries `degraded`, `executor` and `reason`.

A degraded `claude` agent is not this case: claude-only would fail too, so report it.

One JSON line. `findings` are ordered gating-first, then by file, so edits batch per file.

- `sev`, `conf`, `loc`, `title`, `body`, `fix` — what is wrong and the smallest change.
- `evidence` — the quoted source text. Grep for it to find the site and every other occurrence.
- `also` — other places the same defect shows; fix them in the same change.
- `status` — `recurring` means the previous round reported it too: the last fix did not land.
- `verdict` other than confirmed is spelled out; `unverified` means not checked, not cleared.
- `anchor: ambiguous|unanchored|missing` — the quote is not where the finding says. Check before acting.
- `counts.rejected` etc. — the full lists are in `<archive>/findings.json` if you need them.

Present findings to the user by severity with `loc` and `title`. `open_questions` are decisions for
the user: never edit code to resolve one.

## 4. Fix

For each finding you act on:

1. Where the finding names a trigger, write the test for it first and watch it fail. A test written
   after the fix proves only that the fix passes it.
2. Name the defect as a construct, grep for the construct (start from `evidence`), fix every occurrence.
3. Enumerate the input space of what you touched — every enum value, struct field, branch, error
   class — and make a test tell the cases apart.
4. Re-read the finding: fix the mechanism it names, not the example it used.

Run tests and the linter. Commit locally; never push without being asked.

## 5. Re-review

Open the next round on the same task with its own scope (the cumulative diff from the starting commit
when looping, every exclusion repeated) and run it with `--profile final` unless the fixes spilled
into code the review has not seen.

Stop on the first of: exit `2`; exit `3` or a non-empty `degraded` that the limit rule in section 3
does not cover (report the failure, not a verdict);
`gating: 0`; a gating finding marked `recurring` while the gating count did not drop (the fix is not
landing — name it); five rounds. A round in which you fixed a
gating finding is never the clean exit — the confirming round is.
