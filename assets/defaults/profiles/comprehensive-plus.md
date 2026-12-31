---
description: comprehensive plus a second adversarial peer on agy, so the adversarial lens runs once on codex and once on agy
extends: comprehensive
models:
  - claude/opus:medium
  - agy/gemini-4-neon:high
  - codex/gpt-6.2-sol:high
agents:
  - {name: bugs+intent,         lenses: [bugs, intent]}
  - {name: conventions+quality,      lenses: [conventions, quality]}
  - {name: docs+tests,        lenses: [docs, tests, comments]}
  - {name: adversarial-codex, lenses: [adversarial, security], model: codex/gpt-6.2-sol:high}
  - {name: adversarial-agy,   lenses: [adversarial, security], model: agy/gemini-4-neon:high}
---
