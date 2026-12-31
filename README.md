# revrs

[![CI](https://github.com/vilinski/revrs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/vilinski/revrs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/vilinski/revrs?sort=semver)](https://github.com/vilinski/revrs/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Runs a structured multi-agent code review across `claude`, `codex`, `agy` and `opencode` and returns
verified findings as JSON on stdout.

A single reviewer misses defects or hallucinates line references. revrs fans out across multiple model
CLIs in parallel with different lenses, checks every quoted line against the file mechanically,
deduplicates by root cause, and runs a separate verification pass against the code. It modifies no
source files and runs no git commands — it is built to be driven by your coding agent, which fixes
what was found and runs the next round.

## Quick start

1. Install `revrs`:

```
brew install vilinski/tap/revrs
```

(Linux without Homebrew / WSL: see [Install](#install) below.)

2. Install the `revrs` skill for your coding agent (see [The skill](#the-skill-for-claude-code-codex-and-agy) for all options):

```
claude plugin marketplace add vilinski/skills && claude plugin install revrs@vilinski
```

3. Ask your agent in any repository:

> `revrs this branch` (or `revrs this branch, fix major findings, and re-review until clean`)

The skill writes the review scope, runs `revrs`, reads the structured report, fixes confirmed defects,
and opens the next round to compare `new`, `recurring` and `gone` findings.

### What a finding looks like

```json
{
  "file": "crates/core/src/commands/conflict.rs",
  "line": 272,
  "severity": "major",
  "confidence": 92,
  "sources": ["bugs+intent", "adversarial-agy"],
  "lenses": ["bugs", "adversarial"],
  "anchor": "ok",
  "verdict": "confirmed",
  "status": "new",
  "title": "conflict.resolve fingerprint omits conflict-marker-size",
  "body": "...",
  "fix": "..."
}
```

Every finding carries the processes that independently reported it (`sources`), whether its verbatim
quote matched the file (`anchor`), the verifier's judgment (`verdict`), and its round-over-round
state (`status`).

## How it works

```mermaid
flowchart LR
    Caller["`Your agent
writes scope`"] --> Find

    subgraph revrs
        direction LR
        Find["`**1. Find**
parallel CLIs + quote check`"]
        --> Dedupe["`**2. Dedupe**
group by root cause`"]
        --> Verify["`**3. Verify**
judge against code`"]
        --> Compare["`**4. Compare**
new, recurring, gone`"]
    end

    Compare --> Report["`JSON report
on stdout`"]
    Report -- findings --> Fix["`Your agent
fixes + tests`"]
    Fix -- next round --> Caller
    Report -- clean --> Done(["Done"])
```

1. **find** — the profile's roster runs in parallel, each agent carrying one or more lenses. Every
   finding quotes the code it is about, and that quote is looked up in the file without a model.
2. **dedupe** — findings from different agents that share a root cause are grouped. The model
   returns groups of ids; text, location, severity and the cross-source confidence boost are derived
   from the grouped findings. The stage runs a model only when two agents reported in the same file.
3. **verify** — one agent per directory group (capped by `--verify-groups`) checks each finding
   against the code and returns a verdict: `confirmed`, `refined`, `rejected`, `immaterial`, or
   `pre_existing`.
4. **compare** — after every model finishes, findings are fingerprinted and compared against the
   previous round to mark each as `new` or `recurring` and list `gone` findings.

A stalled or crashed agent is killed, retried once, then marked degraded while the run continues.
Rate and usage limits are handled automatically by default (`--on-limit auto`, `--quota-threshold 90`,
`--max-wait 6h`): limited agents or stages move onto the next healthy runner or wait for the reset
time without discarding completed stages (see [Quota checks, fallbacks and waiting](#quota-checks-fallbacks-and-waiting)).
Nothing an agent reported is dropped after find: what dedupe does not group is kept as it is, and
what a verifier does not judge is reported `unverified`. Fixing is the caller's part: revrs reads and
reports, and never changes the tree. Its agents are held to reading as far as each CLI allows: codex
runs in a read-only sandbox, agy and opencode are denied their write tools, and claude gets no edit
tools but keeps a shell, where only its instructions stop it from writing.

[OPTIMIZATIONS.md](OPTIMIZATIONS.md) describes what is tuned for token cost and for finding and fixing
defects.

## Install

### The program

On macOS, or on Linux with Homebrew:

```
brew install vilinski/tap/revrs
```

To update, run `brew upgrade revrs`.

On Linux without Homebrew, and on Windows under WSL:

```
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/vilinski/revrs/releases/latest/download/revrs-installer.sh | sh
```

The installer puts `revrs` into `~/.local/bin` and adds that folder to `PATH` when it is not there.
To update, run the same command again.
Each [release](https://github.com/vilinski/revrs/releases) also has an archive for each platform, with a SHA-256 checksum.
Builds exist for macOS (arm64, x86_64) and Linux (arm64, x86_64, static musl, so any distribution).
revrs is Unix only: it stops agents through Unix process groups (`setsid`, `kill` on the group) and locks rounds with `flock`, so on Windows it runs under WSL.

### The skill for Claude Code, Codex and agy

The skill `revrs` tells a coding agent how to use revrs: write the round, run the review, read the report, fix and review again.
It is the plugin `revrs` in the marketplace `vilinski`, in the repository [vilinski/skills](https://github.com/vilinski/skills).
The skill runs the program `revrs`, so install the program first.
It also needs `jq`, and each CLI that the chosen profile starts: `claude`, `codex`, `agy` or `opencode` (`revrs config` shows the roster of each profile).

Claude Code:

```
claude plugin marketplace add \
  vilinski/skills
claude plugin install \
  revrs@vilinski
```

Codex:

```
codex plugin marketplace add \
  vilinski/skills
codex plugin add \
  revrs@vilinski
```

Antigravity (`agy`), which imports the plugins that Claude Code has installed:

```
agy plugin import claude
```

In Claude Code 2.1.275 or later, 1 step is sufficient:

```
/plugin install revrs --marketplace vilinski/skills
```

To get a new version, update the marketplace, and in Claude Code also the plugin.
`agy` imports the updated Claude Code plugins again; without `--force` it keeps the old copy:

```
claude plugin marketplace update \
  vilinski
claude plugin update \
  revrs@vilinski
codex plugin marketplace upgrade
agy plugin import claude --force
```

The [skills CLI](https://github.com/vercel-labs/skills) installs the skill for Claude Code, Codex and agy with one command.
Use one method on one computer: two methods give two copies of the skill.

```
npx skills add \
  vilinski/skills \
  --skill revrs \
  --global \
  --agent claude-code \
  --agent codex \
  --agent antigravity-cli \
  --yes
```

The source of the skill is [skill/SKILL.md](skill/SKILL.md) in this repository.
After each release, [sync-skill](.github/workflows/sync-skill.yml) opens a pull request in vilinski/skills when the skill changed.

## Build

```
cargo build --release        # target/release/revrs, one binary, ~3 MB
cargo test
```

No test spawns a real model.

## Use

revrs runs no git command and reads no diff. The caller writes what is under review into a round:

```
scope=$(revrs new --task pr-123 --round 01-initial | jq -r .scope)
echo "Review the changes on this branch against main. Diff command: git diff main...HEAD" > "$scope"

revrs --task pr-123 --round 01-initial --format compact --fail-on major > report.json 2> run.log
```

Exit code `0` — nothing at or above the gate, `1` — findings, `2` — tool error, `3` — nothing at or
above the gate, but an agent degraded, so the review is partial.

After fixing, open the next round on the same task (`--round 02-after-fix`). Earlier rounds are handed to
every agent as an inventory with an instruction to judge independently, and the new report marks each
finding `new` or `recurring`.

| flag | default | |
|---|---|---|
| `--task`, `--round` | | task name and round name holding the review context (required for a review; also used by `new`, `stats`, `cleanup`) |
| `--profile` | `comprehensive` | the roster to run; `revrs config` lists them |
| `--lenses` | | one agent carrying the named lenses, instead of the profile's roster |
| `--only` | | executors the run may start, e.g. `claude` or `claude,agy`; the rest move onto them (avoiding scarce third-party `agy` models when another kept runner exists), or the run fails with `2` when nothing matches |
| `--review-key` | | path to a caller-generated revision and input inventory for a replayable round |
| `--reuse-find` | | reuse successful finders from a prior quota-limited round of this task (requires `--review-key`, `--only`, and enabled dedupe/verify) |
| `--on-limit` | `auto` | what to do on preflight or mid-run quota limits: `auto` (fallback first, then wait for reset), `fallback`, `wait`, or `fail` |
| `--quota-threshold` | `90` | preflight quota threshold in percent (`1`–`100`); block or fall back once a window reaches this used share (`100` blocks only when full) |
| `--max-wait` | `6h` | cap on total time spent waiting for quota resets under `--on-limit auto\|wait` (`0` disables waiting; protects against multi-day weekly resets) |
| `--format` | `json` | `json` full report; `compact` one line carrying what a fixer acts on; `markdown` for a person |
| `--fail-on` | `minor` | lowest severity that makes the exit code `1`: `minor`, `major`, `critical` |
| `--min-confidence` | `0` | drop findings below this confidence |
| `--verify-floor` | `none` | findings below this severity skip verification and are reported `unverified`: `none`, `major`, `critical` |
| `--no-dedupe`, `--no-verify` | off | skip a stage |
| `--no-check` | off | start although a CLI is missing, signed out or at its usage limit, for example when extra usage pays |
| `--preserve-anthropic-api-key` | off | pass `ANTHROPIC_API_KEY` to model CLIs instead of scrubbing it from their environment |
| `--progress` | `auto` | `full` or `brief` stderr log; `auto` is brief unless stderr is a terminal. `full` also asks agents to narrate |
| `--idle-timeout`, `--hard-timeout` | `2m`, `20m` | per-attempt watchdogs (while `--idle-timeout` is left at default, `agy` and `opencode` get `5m`) |
| `--max-parallel`, `--verify-groups` | `6`, `6` | how many agents run at once, and how many verifiers a round may start |
| `--codex-sandbox` | `read-only` | the sandbox codex agents run under: `read-only`, `workspace-write`, `danger-full-access` |
| `--workdir` | current dir | directory the review subprocesses run in |
| `--tasks-dir` | `./.revrs/tasks` | root directory holding task directories |
| `--config-dir` | `~/.config/revrs` | directory holding user config and prompt overrides |

| profile | roster |
|---|---|
| `comprehensive` | `bugs+intent`, `conventions+quality`, `docs+tests` (`docs`, `tests`, `comments`) on one model, plus an `adversarial`+`security` peer on another |
| `comprehensive-plus` | the same with a second adversarial peer on a third model |
| `focused` | one `bugs` agent plus the adversarial peer, for a small change |
| `final` | `bugs+intent` (`bugs`, `intent`, `fixes`) plus the adversarial peer, reporting major and above — for a round of fixes |
| `grill-me` | two lens pairs, each on two models, every agent adversarial |
| `expert` | two models at `xhigh` effort, each carrying every code lens — also reads a plan or a design |

To run any profile on a single CLI on purpose, add `--only claude`, `--only codex` or `--only agy`: the profile keeps its shape and lenses.
Under `on-limit = auto` (the default) or `fallback`, a usage limit needs no `--only`: when every other CLI is limited, the `models:` list moves the whole review to the free one.

Lenses: `bugs`, `intent`, `conventions`, `quality`, `docs`, `tests`, `comments`, `adversarial`,
`security`, `fixes`.

Subcommands that print JSON and start no review: `config` (everything that resolved — knobs,
profiles, lenses, stages, vocabulary, tasks), `check`, `new`, `init`, `stats`, `cleanup`.
`offline --image <id>` runs a local offline reviewer in Docker on a patch from stdin (see
[Run a local reviewer without network access](#run-a-local-reviewer-without-network-access)).

Runtime knobs layer as flag, then `./.revrs/config`, then `~/.config/revrs/config`, then built-in
default. `revrs config` (and the template written by `revrs init`) lists the INI-backed knobs;
per-invocation flags such as `--task`, `--round`, `--only`, `--lenses`, `--min-confidence` and
`--no-*` are CLI-only.

## Profiles, lenses and models

Everything that shapes a review is a markdown file, resolved per file across `./.revrs/`,
`~/.config/revrs/` and the built-in defaults. `revrs init` copies the resolved tree into `./.revrs/`.

- **add** — drop `profiles/<name>.md` or `lenses/<name>.md` into either directory; no
  registration step.
- **replace** — a file with a built-in's name wins over it.
- **remove** — a file with a built-in's name whose front matter says `disabled: true`.

A profile names who runs what. One `model:` string selects binary, model and effort together —
`<binary>[/<model>][:<effort>]` (efforts: `low`, `medium`, `high`, `xhigh`, `max`) — for the whole
profile, per agent, or per stage (`dedupe`, `verify`). Use `models:` instead of `model:` on a profile
or agent to define a priority-ordered list: the first entry is the primary runner, and the remaining
entries are fallbacks tried in order when `--only` or a quota limit moves work:

```yaml
---
description: house review
extends: comprehensive            # use that profile's text; omit to write your own body
models:
  - claude/opus:medium            # primary
  - agy/gemini-4-neon:high        # first fallback
  - codex/gpt-6.2-sol:high        # second fallback
agents:
  - {name: bugs+intent, lenses: [bugs, intent]}
  - {name: peer,      lenses: [adversarial, security], models: [codex:high, agy/gemini-4-neon:high]}
  - {name: qwen,      lenses: [bugs], model: opencode/ollama/qwen3:8b}
stages:
  verify: claude/sonnet:low
---
```

The binaries are `claude`, `codex`, `agy` and `opencode`; whatever a profile names must be installed
and signed in. [Quota checks](#quota-checks-fallbacks-and-waiting) tell you before the review starts.
`opencode` fronts any provider it is configured for, which is how a model without a
CLI of its own — Qwen, DeepSeek, a local Ollama model — joins a roster. The model names in the
built-in profiles are defaults to edit, not requirements.

`REVRS_CLAUDE_BIN`, `REVRS_CODEX_BIN`, `REVRS_AGY_BIN`, `REVRS_OPENCODE_BIN` replace the binary
started for an executor.

### Quota checks, fallbacks and waiting

Before a review starts, revrs asks each CLI that the review would use whether it can work.
It calls no model for this, so the check costs nothing and takes a few seconds.
`revrs check` does the same without a review and takes the same `--profile`, `--only`, `--lenses`
and `--quota-threshold`.

| CLI | installed | signed in | usage limit |
|---|---|---|---|
| `claude` | yes | yes | yes (per-model windows scoped, e.g. Opus or Sonnet) |
| `codex` | yes | yes | yes (bypassed when credits or `CODEX_API_KEY` pay) |
| `agy` | yes | no | yes (per model family: `gemini-*` vs `claude-*`/`gpt-*`) |
| `opencode` | yes | no | no |

Any usage window at or above `--quota-threshold` (default `90%`) counts as limited before launch.
Before `find` starts, revrs prints a one-line `quota groups:` summary on stderr (never stdout)
showing how many agents and stages will draw from each quota group and their current peak usage.

- **Missing binary or signed-out CLI**: always stops before claiming the round (exit `2`), naming
  the cause and any working `--only`.
- **Quota or rate limit (preflight or mid-run)**:
  - `on-limit = auto` *(default)*: moves only the limited agents or stages onto the next healthy
    fallback runner (from agent/profile `models:`, or another healthy kept runner,
    strictly respecting `--only`). If no healthy fallback remains, waits until the provider's exact
    reset time — provided it fits within `--max-wait` (default `6h`, which covers 5-hour windows
    without hanging on multi-day weekly resets; if a provider omits a parseable reset timestamp,
    polls every 60s for a bounded number of attempts) — releasing parallel slots while sleeping and
    canceling cleanly on Ctrl-C.
  - `on-limit = fallback`: falls back across healthy quota groups, but fails/degrades instead of
    waiting when all groups are exhausted.
  - `on-limit = wait`: waits for the current runner's reset time (up to `--max-wait`) without
    switching models.
  - `on-limit = fail`: stops before claiming the round (exit `2`) with the reset time and working
    `--only`, or degrades the limited agent/verifier mid-run so the caller can decide manually.

An answer that revrs does not understand does not stop the review.
revrs cannot see whether you pay for extra usage of `claude`, so a used-up limit triggers `on-limit`
unless you pass `--no-check` to start anyway.
When `REVRS_CLAUDE_BIN` or another such variable is set, revrs only checks that the file exists and can run.
This applies to each value other than the plain name of the CLI, also to the full path of the real CLI.
With `CODEX_API_KEY`, revrs does not check the login and the limit of codex.

### Settings the agents do not load

The reviewed checkout must not run code on your machine, and no file in it may loosen what an agent can do.

- `claude` starts with an empty `--setting-sources`.
  It loads neither your `settings.json` nor the `.claude/settings.json` of the checkout, whose hooks would otherwise run during the review.
  By the Claude Code documentation this also leaves out `CLAUDE.md` and `.claude/rules/`.
  Write the rules that the review must apply into `./.revrs/profile.md`, or for one round into its `input/profile.md`.
  A round profile replaces `./.revrs/profile.md`, so copy that text into it first.
  Managed settings still apply.
  `claude` has no sandbox here: its reviewer has no tool that edits files, but its `Bash` runs with your rights.
  To give the agents a setting, such as an `apiKeyHelper`, name a wrapper in `REVRS_CLAUDE_BIN` that runs `claude` with `--settings <file>`.
  Keep the wrapper, the file and everything it names outside the checkout.
- `codex` starts with `--ignore-user-config`, `--ignore-rules`, `--disable hooks`, `--disable apps` and `approval_policy=never`.
  MCP servers, hooks and commands that an `allow` rule names otherwise start outside the sandbox.
  In a project that you marked as trusted, the checkout can name them itself.
  `--disable apps` keeps the connectors of your ChatGPT account away, for example to your mail or your files.
  The installed codex must know these flags (checked with 0.178).
  Your `config.toml` does not apply, but your login does.
  To give the agents a setting, such as a `model_provider`, name a wrapper in `REVRS_CODEX_BIN` that runs `codex -c <key>=<value> "$@"`.
  codex still reads the `AGENTS.md` of the checkout.
- `opencode` skips the project configuration of the checkout.
- No git command of a reviewer runs a hook of the checkout: revrs adds `core.hooksPath=/dev/null` to `GIT_CONFIG_PARAMETERS`.
  With a relative `core.hooksPath`, git would take the hooks from the reviewed tree.
- `agy` may not write files, but revrs does not keep it from loading its own settings or those of the checkout.
  Do not use it on a branch that you do not trust.

The `.revrs/` directory of the checkout is different: revrs does load it, and its prompts and settings steer the agents.
Read it before you review a branch that you do not trust.
One setting is held back: `codex-sandbox` in `./.revrs/config` may only be `read-only`.
Any other value there is an error until you remove the key or pass `--codex-sandbox` yourself.

A codex agent that runs inside another macOS sandbox can start no command and so reads no code.
If it then reports nothing, revrs marks it degraded instead of counting a clean review.
If it reports findings, revrs keeps them and adds a warning to the report.
A codex verifier in that state leaves its findings `unverified`, and the report says why in `warnings`.
revrs knows this state only by the message of macOS; on Linux it goes undetected.

### Claude prompt cache

revrs requests a five-minute prompt cache for each Claude process with `FORCE_PROMPT_CACHING_5M=1`.
The setting applies to find, dedupe, verification and retries.
It leaves other executors and the parent shell unchanged.
revrs preserves your choice if the environment contains any of these variables, even with an empty value.

- `FORCE_PROMPT_CACHING_5M`
- `CLAUDE_CODE_PROMPT_CACHE_TTL`
- `CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL`
- `ENABLE_PROMPT_CACHING_1H`
- `ENABLE_PROMPT_CACHING_1H_BEDROCK`

Check the Claude result event under `usage.cache_creation` for actual five-minute and one-hour writes.
The provider and CLI determine the actual cache lifetime and charges.

## What a finding carries

`id`, `file`, `line`, `end_line`, `severity`, `confidence`, `title`, `body`, `fix`, `kind` (`question`
or `pre_existing` when routed out of defects), `sources` (the agents that raised it), `lenses`,
`verdict` (`confirmed`, `refined`, `rejected`, `immaterial`, `pre_existing`, `unverified`), `reason`,
and:

- `evidence` — the source text the finder quoted.
- `anchor` — what looking that quote up found: `ok`, `moved` (found in one other place; the line was
  corrected), `ambiguous` (found in several places, none at the line), `unanchored` (the file does
  not contain it), `missing` (no such file in the working tree).
- `also` — other places the same defect was reported from.
- `fp` — a fingerprint of file and evidence, stable across rounds and reworded titles.
- `status` — `new` or `recurring` against the previous round; the report's `gone` list is what the
  previous round reported and this one did not.

Every round keeps a full archive beside its input: composed prompts, each agent's verbatim output,
findings after every stage, an event log and a manifest with per-agent and per-stage token usage.

revrs publishes `manifest.json` in one rename after it writes both reports.
A failed write leaves the empty claim in place.
If a round already contains artifacts, open a new round and copy the inputs there.
History and comparisons exclude truncated manifests from older versions.
The `stats` command lists these damaged records in `skipped`.

## Restrict the material for a review

The caller defines three limits in scope.md.
List what the reviewers may read, what they may report and what the provider may receive.
Every file a model can read can reach its provider.
Use the intersection of read and disclosure permissions for the export.
Check the contents of both revisions for secrets and unrelated data.

Run this caller utility from the checkout with full commit IDs.
Use the merge base as BASE for a three-dot comparison.
Choose a trusted directory outside the checkout.

```sh
bundle=$(python3 tools/export_review.py "$BASE" "$HEAD_SHA" \
  "$TMPDIR" src assets/defaults README.md) || exit 1
```

The utility exports raw regular blobs from each commit and a change map.
It uses literal repository paths and rejects links, submodules, unsafe names, file-to-directory changes and unmatched requests.
It omits Git history, local edits, filters, executable permissions and files outside the list.
It records Git modes in the map.
A rename across the boundary appears as an addition or deletion.
Check the map and narrow the reporting scope as necessary.

For strict limits, transfer only this bundle to an isolated worker with a clean home and approved provider access.
Mount both trees read-only.
Start revrs in an empty directory with fresh configuration and a fresh task store.
Copy only scope.md into the new round input and set `--workdir` to the exported head directory.
Keep the source repository, other tasks, host credentials, inherited Git variables and unrelated mounts out of the worker.
Disable automatic tool integrations and prevent reviewers from reading each other's output.
If the worker cannot enforce the requested limits, stop before launching models.
The export limits the data you transfer.
Neither a working directory nor a prompt confines a process.

### Run a local reviewer without network access

Use `revrs offline` for one approved text patch.
Prepare and inspect the patch yourself.
Include only material the reviewer may receive.
Use the full local Docker image ID from a trusted build.

```sh
revrs offline --image "$REVIEWER_ID" < approved.diff
```

The ID starts with `sha256:` and has 64 lowercase hex digits after the colon.
Tags and remote references do not select an image.
The command uses the local Docker socket at /var/run/docker.sock and never pulls an image.
It skips project settings, model CLIs, history, archives and quote checks.
It does not change the isolation of Claude, Codex, agy or any ordinary review.

Build a Linux image with an executable /reviewer and all its dependencies, including any local model weights.
Use a CPU model that fits in 8 GiB with at most 128 processes and threads.
Include /bin/sh and the BusyBox utilities in [the startup checks](assets/offline.sh).
Install these utilities, including timeout, under /bin or /usr/bin.
Declare no volumes and no environment settings except PATH.
Use a trusted reviewer that treats stdin as data and never executes patch text or tool calls.
Keep secrets out of all layers, metadata and weights.
An image ID identifies bytes but cannot certify their contents.
Trust the local Docker installation, daemon, kernel and inspected image, including its startup utilities.

The container runs as UID and GID 65534 with a read-only root, no capabilities, no external network and no host directory mounts.
Docker still provides system files, virtual filesystems and loopback.
The startup script checks mounts, network interfaces, privileges and write access before starting /reviewer.
The reviewer gets a fixed PATH and HOME.
The host reads a nonempty patch of up to 16 MiB.
It allows 15 seconds for Docker inspection and 630 seconds for the Docker run.
The reviewer gets 600 seconds inside the container.
It must read stdin through EOF and exit with status 0.
Write one JSON object to stdout.
Set `patch_sha256` to the lowercase SHA-256 digest of the exact input bytes, including any final newline.
This confirms receipt of the bytes.
You must still trust the reviewer to analyze them.
Use one-based patch line numbers and nonempty descriptions in `findings`.
Use an empty array for a clean patch.
For example, the following Python code formats a response.

```python
import hashlib
import json
import sys

patch = sys.stdin.buffer.read()
findings = review(patch)  # Your local model returns a list of findings.
# Example entry: {"patch_line": 5, "description": "Missing input can panic."}
print(json.dumps({"patch_sha256": hashlib.sha256(patch).hexdigest(),
                  "findings": findings}))
```

revrs prints the array under `findings` and exits with 0 for no findings or 1 for findings.
It discards the reviewer's stderr.
Treat the report as untrusted text that can contain parts of the patch.
A failed check, unavailable runtime, reviewer error, invalid response or output above 4 MiB gives exit 2 without a report.
There is no fallback to a host reviewer.

Run `cargo build` and `python3 tests/offline.py` with the Alpine image named in the test available locally.
The test builds temporary reviewer images and removes them after the run.

## Refresh a profile after an upgrade

A project or user file replaces the entire embedded file with that name.
A copy that changes only Opus to Sonnet also freezes the prompt.
Ordinary `revrs init` copies the winning overrides and leaves existing profiles intact.
To compare with the installed defaults, run this in a subshell with a fresh directory.
Set old to the actual winning profile.
Repeat for final.md as necessary.

```sh
(
  set -eu
  old="$HOME/.config/revrs/profiles/comprehensive.md"
  scratch=$(mktemp -d)
  cd "$scratch"
  revrs init --config-dir "$scratch/empty" >/dev/null
  python3 - "$old" ".revrs/profiles/${old##*/}" <<'PY'
from pathlib import Path
import sys
def split(path):
    header, sep, body = Path(path).read_bytes().partition(b"\n---\n")
    if not header.startswith(b"---\n") or not sep or not body.strip():
        raise ValueError("expected a profile with a body and LF endings")
    return header + sep, body
with open("candidate.md", "xb") as out:
    out.write(split(sys.argv[1])[0] + split(sys.argv[2])[1])
PY
  echo "$scratch/candidate.md"
  diff -u "$old" candidate.md
)
```

The candidate retains all original metadata, including models and agents.
Review the diff, back up the original and install the candidate only if the changes fit.
To inherit future body updates, remove the same-name override after backup.
Create a differently named profile with the original metadata and `extends: comprehensive` or `extends: final`.
Leave the body empty and select the new name with `--profile`.
There is no model-only CLI flag.

## Resume a review after a finder hits a limit

Use this option only with a trusted archive, immutable checkout and fixed review inputs.
The caller verifies the full target commit, clean worktree, dependencies and base before each run.
Include both IDs in scope.md.
Copy any inherited project profile into input/profile.md first.
Run the caller utility on each round after preparing its input.
Keep the key outside the task directory.

```sh
key=$(mktemp)
python3 tools/review_key.py "$HEAD_SHA" "$input" > "$key" || exit 1
revrs --task "$task" --round 01 --profile focused --review-key "$key"
```

If only quota limits degraded finders, create round 02 and copy the identical input tree.
Set input to the new input directory.
For example, if Codex hit its limit, use Claude and agy for the remaining work.

```sh
python3 tools/review_key.py "$HEAD_SHA" "$input" > "$key" || exit 1
revrs --task "$task" --round 02 --profile focused --review-key "$key" \
  --reuse-find 01 --only claude,agy
```

The caller supplies SHA-256 hashes and the revision.
revrs checks file identities, sizes and change times against the key before and after the run.
It compares the revision, input hashes, prompt origins, version, settings and work directory with the completed source manifest.
It checks the find snapshot hash before reuse.
These checks detect stale keys and accidental changes on local filesystems with reliable change times.
Keep the executor environment and wrapper dependencies fixed.
The key includes executable paths and file metadata.
These checks cannot authenticate a dishonest caller, a rewritten archive or an unreported checkout change.
Use a full rerun if any assumption fails.

Keyed rounds omit prior inventory from prompts.
The report marks reused sources with reused_from and charges their tokens only in the original round.
The retry checks quotes again and runs normal dedupe and verification on the combined results.
Use `--verify-floor none` in both rounds to check every severity.
Without `--reuse-find`, `--only` still reruns all finders.

## Compare rounds offline

```sh
revrs stats --task "$task" | jq '.tasks[].rounds[]'
```

Each row lists agent and stage tokens, time and cost.
Agent duration includes the wait for a slot and retries.
Parallel durations overlap.
The cost object sums Claude result totals and OpenCode step prices in USD.
Codex and agy report no price.
The object counts missing prices in unknown.
Treat known_usd as a subtotal when unknown is positive.
A missing provider price or historical cost record leaves total_usd and usd_per_kept_finding null.
An empty result also leaves the unit price null.
Provider reports can differ from invoices.
The kept count precedes confidence filtering and includes unverified findings.
Check quality, rejected findings, missing agents and verification settings before comparing prices.

The change_from_previous object subtracts the preceding round in time order.
Agent and stage comparisons match names.
Check for model, scope and executor changes before interpreting differences.
A missing finding can reflect a changed scope or a missed defect.
Counts alone cannot establish recall.

Run the regression checks without provider calls after fetching build dependencies.

```sh
cargo test --locked --offline
python3 tests/export_review.py
```

Recorded CLI streams check provider usage and prices, including a quota refusal.
Local stand-ins exercise a missed unlock, duplicate evidence, a false quote, a question and a failed merge.
The tests check the expected verdicts, attribution, missing agents, retry call count and accounting.
These scenarios test the pipeline. They do not measure live model quality or savings.

## License

MIT.
