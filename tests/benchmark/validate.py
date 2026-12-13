"""Check the benchmark without a model, a checkout history or a network."""
import difflib
import json
from pathlib import Path
import re
import subprocess
import tempfile


def validate(folder):
    assert {p.name for p in folder.iterdir()} == {"expected.json", "goal.md", "change.diff"}
    answer = json.loads((folder / "expected.json").read_text())
    assert type(answer["defect"]) is bool
    assert isinstance(answer["description"], str) and answer["description"].strip()
    assert re.search(r"\b[0-9a-f]{7}\Z", answer["source"])
    assert (folder / "goal.md").read_text().strip()
    lines = (folder / "change.diff").read_text().splitlines(True)
    path = lines[0].removeprefix("--- a/").strip()
    assert path in ("src/logic.rs", "src/logic.py")
    old, new = [[s[1:] for s in lines[3:] if not s.startswith(skip)] for skip in "+-"]
    assert old != new and lines == list(difflib.unified_diff(old, new, "a/"+path, "b/"+path, n=99))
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
    assert sorted(p.name for p in root.iterdir()) == [f"{i:02}" for i in range(1, 21)]
    assert sum(validate(p) for p in sorted(root.iterdir())) == 10
    print("20 valid cases, 10 defects and 10 controls")
