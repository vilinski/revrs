---
name: revrs
description: Run a multi-agent review of a branch, PR, plan or document with revrs and report the findings; when asked, fix them and re-review. Use when asked to "revrs this", review a change with several models, fix what a review found, or loop review-fix until clean.
---
# revrs

revrs is a black box: you write the review context to disk, it runs reviewers and returns findings.
It runs no git command. You do.

If `revrs --version` fails, revrs is not installed. Stop and tell the user to install it, on macOS or
on Linux with Homebrew with `brew install vilinski/tap/revrs`, otherwise with the installer from
https://github.com/vilinski/revrs#install.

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
`executor` and `reason`. When every degraded agent's reason says rate limited or usage limit, it was lost
to quota, not to the change: rerun the same profile with `--only` naming the profile's executors that hit
no limit (`revrs config` shows each profile's roster and stage runners). Every agent and stage on a
limited executor then runs on a kept one with its own lenses, so the review keeps its shape, and the
compact report lists each moved agent in `moved_from` with the runner the profile named. Open the next
round (`revrs new`), copy the failed round's `input/` into it, and run it.

- **Nobody can answer**: you run headless (`claude -p`, CI, a schedule), were told to go on without
  asking, or loop (section 5): rerun at once. Say in one line of the report which executor was out,
  until when (the reason quotes the reset time when the CLI gave one), and which agents ran without
  their own vendor.
- **Otherwise a person is there:** ask before you rerun. The choices are `--only <kept executors>` now,
  the partial review as it is, or a wait until the reset time.

Until that reset time, run every new round with the same `--only`, asked or not as above, instead of
letting the limited executor fail again. When the reason gives no reset time, keep `--only` for the rest
of this session. A later session finds the limit in the task's newest round that started the limited
executor, not simply the last round: in that round's `findings.json`, `sources.agents[]` carries
`degraded`, `executor` and `reason`, and an agent with `moved_from` ran under `--only` and did not start it.

When the limited executors are the only ones the profile has, `--only` has nothing to move to and exits
`2`: report the limit and its reset time.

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

Fix only when the user asked for fixes or for a loop. A request for a review alone ends with the
report of section 3, headless or not.

For each finding you act on:

1. Where the finding names a trigger, write the test for it first and watch it fail. A test written
   after the fix proves only that the fix passes it.
2. Name the defect as a construct, grep for the construct (start from `evidence`), fix every occurrence.
3. Enumerate the input space of what you touched — every enum value, struct field, branch, error
   class — and make a test tell the cases apart.
4. Re-read the finding: fix the mechanism it names, not the example it used.

Run tests and the linter. Commit locally; never push without being asked.

## 5. Re-review

You loop when the user asked you to repeat review and fix until the review is clean ("loop it", "until
clean"), and also when you fix while nobody can answer: you run headless (`claude -p`, CI, a schedule) or
were told to go on without asking. Then you open each next round without asking. Otherwise a person reads each
round: ask before you open the next one.

Open the next round on the same task with its own scope (the cumulative diff from the starting commit
when looping, every exclusion repeated) and run it with `--profile final` unless the fixes spilled
into code the review has not seen.

Stop on the first of: exit `2`; exit `3` or a non-empty `degraded` that the limit rule in section 3
does not cover (report the failure, not a verdict);
`gating: 0`; a gating finding marked `recurring` while the gating count did not drop (the fix is not
landing — name it); five rounds, not counting a limit rerun from section 3. A round in which you fixed a
gating finding is never the clean exit; the confirming round is.

One exception, only when you do not loop:
when every fix since the last round changes only the lines its finding names, and each comes with a
test that failed before the fix and passes now, you may stop without a confirming round. Name each
such fix and its test in the report, and say that nobody reviewed the fix again.
