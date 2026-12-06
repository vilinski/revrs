---
description: every code lens across four claude agents, with no codex peer
extends: comprehensive
model: claude/opus:high
agents:
  - {name: bugs+intent,    lenses: [bugs, intent]}
  - {name: conventions+quality, lenses: [conventions, quality]}
  - {name: docs+tests,   lenses: [docs, tests, comments]}
  - {name: adversarial,  lenses: [adversarial, security]}
---
