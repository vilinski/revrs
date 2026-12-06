---
description: every code lens across four codex agents, deduped and verified by codex, with no claude anywhere
extends: comprehensive
model: codex/gpt-6.2-sol:high
agents:
  - {name: bugs+intent,    lenses: [bugs, intent]}
  - {name: conventions+quality, lenses: [conventions, quality]}
  - {name: docs+tests,   lenses: [docs, tests, comments]}
  - {name: adversarial,  lenses: [adversarial, security]}
---
