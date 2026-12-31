---
description: every agent adversarial — bugs+intent and conventions+quality, each run once on claude and once on codex
extends: comprehensive
models:
  - claude/opus:medium
  - agy/gemini-4-neon:high
  - codex/gpt-6.2-sol:high
agents:
  - {name: bugs-claude, lenses: [bugs, intent, adversarial]}
  - {name: bugs-codex,  lenses: [bugs, intent, adversarial], model: codex/gpt-6.2-sol:high}
  - {name: conventions-claude, lenses: [conventions, quality, adversarial]}
  - {name: conventions-codex, lenses: [conventions, quality, adversarial], model: codex/gpt-6.2-sol:high}
---
