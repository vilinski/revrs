# Offline review benchmark

Run `python3 tests/benchmark/validate.py` with Python 3.9 or later and Rust.
The validator reconstructs each patch, checks the labels and compiles both versions.
It does not score model output.

Use a separate empty workspace for each case.
Copy only `goal.md` and `change.diff` there.
Keep the answer key and repository history outside the reviewer's reach.
Ask for defects in the added code that violate the goal.
Compare the reported effect with `expected.json` after the run.
Count a hit only when the finding explains the effect.
Record unrelated findings separately, including false positives on clean controls.

The examples reduce behavior from revrs commits to small functions.
Some use Python to express the same behavior.
The source field names the reference commit.
The patches are reconstructions and synthetic controls, not verbatim historical diffs.
Each goal defines the contract for that case.
