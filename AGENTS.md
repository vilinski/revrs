# Working on this repository

revrs runs a review and returns findings, nothing else. It runs no git command and modifies no source.
The caller writes the review context into a task round; revrs reads paths, never contents — with one
exception, `src/pipeline/anchor.rs`, which reads files a finding names in order to check its quote.

```
cargo fmt && cargo clippy --all-targets && cargo test
```

| path | holds |
|---|---|
| `src/app.rs` | composition root: subcommands, one review, exit code |
| `src/cli.rs` | flags, INI layering (flag > ./.revrs/config > user config > default), context resolution |
| `src/task.rs` | every layout name, name validation, `revrs new` |
| `src/archive.rs` | the claimed round, prior-round inventory, stats, cleanup |
| `src/prompt.rs` | three-layer prompt tree, `model:` grammar, composition |
| `src/finding.rs` | `Finding`, `Report`, stage schemas, compact encodings, fingerprints |
| `src/exec/` | process supervision (`proc.rs`) and one decoder per CLI |
| `src/pipeline/` | stagger, find, dedupe, verify, anchor check |
| `src/progress.rs` | stderr renderer |
| `assets/` | embedded prompts, schemas, config template |
| `tests/fixtures/` | recorded CLI output; `tests/fake/` stand-in CLIs for end-to-end runs |

Rules that are easy to break:

- **stdout carries the report or a subcommand's JSON, never anything else.**
- **A source is a process.** `sources` is assigned in `find::parse` and derived by id in `dedupe::apply`;
  no schema exposes it, and the confidence boost counts distinct agent names.
- **Nothing a finder reported may be lost after find.** Dedupe groups ids; an id it forgets is kept,
  a failed dedupe falls back to ungrouped. Verify marks what it did not judge `unverified`.
- **An archive write failure fails the run**, except a per-agent tee, which degrades that agent.
  `manifest.json` is written last and is what marks a round as run.
- **Events that open the stagger gate are `Activity` and `Progress` only.** A banner or an idle-timeout
  notice is `Info`.
- A new knob goes in `KNOBS` in `src/cli.rs`, the flag list beside it, and `assets/config.ini`; a test
  checks the template against the table.
- Prior rounds reach a prompt only as the inventory `archive::history` builds (counts, no finding text),
  always followed by the independence guard. Round-to-round comparison happens after every model has
  finished, in `Report::compare_with`.
