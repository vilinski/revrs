---
description: correctness defects — logic and boundaries, absent values, concurrency, resource lifetime, failure handling
---
## Lens: bugs

Hunt for code that does the wrong thing when it runs. Read the changed code and the code that calls
it; a defect is often only visible from the caller's side.

Look for:

- logic that is inverted, off by one, or wrong at the boundary — empty input, a single element, the
  last iteration, a zero or default value
- absent, null or uninitialized values used on a path that can actually produce them
- concurrency: state shared without synchronization, a lock not released on every way out, a wait
  that can block forever, background work outliving what it writes to
- resources acquired and not released when a step fails — files, connections, timers, subscriptions
- failures ignored, swallowed, or passed on without the detail needed to act on them
- a failure path that leaves state half-updated
- state persisting between calls where the caller assumes it does not

For each candidate, name the input or sequence that triggers it before you report it. If you cannot
produce one, you have found a smell rather than a bug — leave it out.
