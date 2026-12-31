---
description: one bugs lens on claude plus an adversarial codex peer, for a small or time-boxed change
extends: comprehensive
models:
  - claude/opus:medium
  - agy/gemini-4-neon:high
  - codex/gpt-6.2-sol:high
agents:
  - {name: bugs, lenses: [bugs]}
  - {name: adversarial, lenses: [adversarial], model: codex/gpt-6.2-sol:high}
---
