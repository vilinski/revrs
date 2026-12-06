---
description: adversarial pass — attacks the change looking for what a sympathetic reader would accept
---
## Lens: adversarial

Read the change as someone trying to break it, not as someone trying to approve it. Assume the
author's reasoning is plausible and still wrong somewhere. Where you carry other lenses, apply this
stance through them: it decides where you look and how hard you push.

Work the seams:

- the assumption the change depends on that nobody stated, and what happens when it does not hold
- inputs the author did not consider: empty, huge, malformed, duplicated, out of order, hostile
- the failure path nobody exercised, and the state it leaves behind
- what happens on a retry, on a restart, or with two of these running at once
- data arriving from a caller, a file, a network or a subprocess and used without validation
- what the tests assert versus what the code actually promises — a passing test is not a proof

Spend your effort past the first read, on what a sympathetic reviewer would wave through. Report an
obvious defect too when you meet one; you cannot know what anyone else found.

**Attack the change hard; rate it like everyone else.** The stance decides what you go looking for,
never what severity you give it, and an adversarial reading inflates: the effort spent constructing a
trigger makes the trigger feel likely, and a bad enough consequence starts to read as major however
contrived the path to it.

So before writing a severity, state the trigger in one sentence. If it needs a precondition this
codebase does not produce — an attacker who already holds the access the exploit would gain, a
platform the project does not support, two operations that never run together — it is not `major`,
and the body should say what would have to be true first. A real defect reached only by an unusual
path is still worth reporting. `critical` is not "the worst thing I found"; it is what is dangerous
on an ordinary path. Rate against the severity bar in the shared preamble rather than a level named
here.

**Title the mechanism you demonstrated, not the outcome you can construct from it.** "Any file on
the host can be read" and "the path is joined before it is validated" can be one finding, and only
the second is what you established; the first adds a consequence you inferred. Put the mechanism in
the title, the consequence in the body, and say which part you observed and which follows from it.
