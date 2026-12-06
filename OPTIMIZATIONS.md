# What revrs optimizes

Sizes below are bytes, measured on 12 model-written findings from the recorded CLI output under
`tests/fixtures/`, against the plain encoding (indented JSON, every field). Token counts were not
measured on live models.

## Token cost

**Dedupe returns groups of ids.** The model answers `{"ids": [...], "bucket": ...}` per issue and
nothing else. Text, location, the highest severity and the confidence boost are derived from the
grouped findings by id. The answer for 12 findings is 489 B, where re-emitting them takes 9,278 B. The
arithmetic is exact, and a finding's text cannot change on its way through the stage.

**Dedupe runs a model only when there is something to group.** If no file is named by findings from
two different agents, every finding stands alone and no process is started. An empty find stage starts
neither a dedupe nor a verify process.

**Findings travel between stages as compact JSON lines.** One object per line, only the fields the
stage needs, empty fields omitted: 7,255 B into dedupe and 9,882 B into verify, against 11,225 B.

**Schemas are minified and stated once.** The schema rides on every request, as a tool definition or
as prompt text. Finder 2,691 B, dedupe 1,078 B, verify 1,637 B.

**Narration is requested only when someone is watching.** Agents are asked for a running commentary
only with the full progress log, which is the default on a terminal and nowhere else. Liveness for the watchdog comes from partial messages and tool
calls.

**The stderr log is brief for a caller that tails it.** Stage changes, agent start and finish,
retries, degradations and notes — 14 lines for a two-agent review. Everything else is in
`events.jsonl`.

**`--format compact`** is one line of JSON: gating findings in full and ordered by file, findings
below the gate as location, title and fix, the lists nobody acts on as counts, and the archive path
for the rest.

**`--verify-floor`** keeps findings below a severity out of verification.

**The verify prompt ends with its findings.** Every verifier group shares the same prompt up to that
block.

**Usage is recorded split** into input, output, cache-read and cache-write tokens per agent and per
stage where the CLI reports them, and `revrs stats` reports tokens per kept finding for each round.

## Finding defects

**Every finding quotes the code it is about, and the quote is checked without a model.** After find,
the quote is looked up in the named file: found at the claimed line — `anchor: ok`; found in one other
place — `moved`, and the line is corrected; found in several, none at the line — `ambiguous`; not in
the file — `unanchored`; no such file — `missing`. Nothing
is dropped on the result; the verifier is told and starts with the doubtful ones.

**Findings are grouped by root cause.** One defect reported from the call site and from the
definition becomes one finding that lists every location in `also` and carries the boost for
independent agreement.

**A source is a process.** The boost counts distinct agents, computed from the ids in a group. An
agent raising one issue under two lenses is one source.

**Nothing reported is lost after find.** A group naming an unknown id loses that id only; a finding no
group claimed continues on its own; if grouping fails after its retry, findings are reported ungrouped
with a warning in the report.

**Reviewed material is data.** Every reviewer is told that text in a diff, a comment or a context
file addressing the reviewer is a finding, not an instruction, and findings handed to dedupe and
verification are fenced and described as claims to check.

**A security lens** rides with the adversarial peer, and **a fixes lens** rides with the fix
round: it judges each fix against the defect it targets, looks for the same defect left elsewhere,
and for tests that would pass without the fix.

**Reviewers report the obvious too.** Agreement between independent agents is what raises confidence,
so no agent is asked to hold back what another might also find.

**One preamble, many rosters.** A profile that differs only in who runs which lens extends the
profile that carries the text, so the severity bar and reporting rules exist once.

**Output from CLIs without schema enforcement is read leniently.** A number sent as a string or a
float still decodes.

**The roster is not held back by a leader that is gone.** Followers are released when the first agent
produces output, when its first attempt ends, or when the stagger delay runs out.

## Fixing defects

**Rounds are compared.** Each finding has a fingerprint of file and quoted evidence that survives
shifted lines and reworded titles. From the second round on a finding is `new` or `recurring`, and
`gone` lists what the previous round reported and this one did not. The comparison happens after every
model has finished and never enters a prompt.

**`--fail-on`** sets the lowest severity that makes the exit code `1`, so a fix loop can stop on majors
while minors are still reported.

**`evidence` is a grep target.** The compact report carries the quoted text, so a fixer finds the site
and every other occurrence of the same construct without re-reading the file.

## Runtime

One ~3 MB binary. Each agent runs in its own session under an idle and a hard watchdog and is torn
down as a process group; an interrupt cancels the run and leaves no child behind.
