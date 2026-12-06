---
description: one bugs lens on claude plus an adversarial codex peer, for a small or time-boxed change
extends: comprehensive
model: claude/opus:high
agents:
  - {name: bugs, lenses: [bugs]}
  - {name: adversarial, lenses: [adversarial], model: codex/gpt-6.2-sol:high}
---
