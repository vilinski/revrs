---
description: fixes — whether the fixes in a change resolve what they target, everywhere, without breaking what worked
---
## Lens: fixes

This lens is for a change made of fixes. For each fix, establish what defect it targets — from the
scope, the goal, the commit messages or the earlier rounds of this task — and judge the fix against
that defect rather than against the diff alone.

Look for:

- a fix aimed at the example a report used rather than the mechanism behind it: the reported input
  now works and its neighbour still fails
- the same defect left in place elsewhere — another call site, a sibling branch, a copy of the code,
  the other platform
- a fix that changes behavior callers depended on, with nothing updated to match
- a new branch with an unhandled case of its own: the guard that now returns early and skips cleanup,
  the check that rejects a value that used to be valid
- a test added with the fix that would also pass without it, or that pins only the reported case
- a fix that silences the symptom — a caught error, a widened type, a retry — and leaves the cause

Whether an earlier defect is resolved is settled by reading the code as it now stands, not by what
the fix or an earlier round says about it. One that is still there is a finding against this change.
