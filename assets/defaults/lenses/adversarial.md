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

Check that the project can produce the required preconditions. Include rare but real failures.

**Title the mechanism you demonstrated, not the outcome you can construct from it.** "Any file on
the host can be read" and "the path is joined before it is validated" can be one finding, and only
the second is what you established; the first adds a consequence you inferred. Put the mechanism in
the title, the consequence in the body, and say which part you observed and which follows from it.
