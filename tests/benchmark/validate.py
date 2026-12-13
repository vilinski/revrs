"""Check the benchmark without a model, a checkout history or a network."""
import difflib
import json
from pathlib import Path
import re
import subprocess
import tempfile


def require(condition, path):
    if not condition:
        raise ValueError(f"Invalid benchmark data in {path}")


def validate(folder):
    require({p.name for p in folder.iterdir()} == {"expected.json", "goal.md", "change.diff"}, folder)
    answer = json.loads((folder / "expected.json").read_text())
    require(type(answer["defect"]) is bool, folder)
    require(isinstance(answer["description"], str) and answer["description"].strip(), folder)
    require(re.search(r"\b[0-9a-f]{7}\Z", answer["source"]), folder)
    require((folder / "goal.md").read_text().strip(), folder)
    lines = (folder / "change.diff").read_text().splitlines(True)
    path = lines[0].removeprefix("--- a/").strip()
    require(path in ("src/logic.rs", "src/logic.py"), folder)
    old, new = [[s[1:] for s in lines[3:] if not s.startswith(skip)] for skip in "+-"]
    require(old != new and lines == list(difflib.unified_diff(old, new, "a/"+path, "b/"+path, n=99)), folder)
    for code in (old, new):
        if path.endswith(".py"):
            compile("".join(code), str(folder), "exec")
        else:
            with tempfile.TemporaryDirectory() as tmp:
                subprocess.run(["rustc", "--crate-type=lib", "--emit=metadata",
                                "-Awarnings", "--out-dir", tmp, "-"],
                               input="".join(code), text=True, check=True)
    return answer["defect"]


if __name__ == "__main__":
    root = Path(__file__).parent / "cases"
    require(sorted(p.name for p in root.iterdir()) == [f"{i:02}" for i in range(1, 21)], root)
    require(sum(validate(p) for p in sorted(root.iterdir())) == 10, root)
    print("20 valid cases, 10 defects and 10 controls")
