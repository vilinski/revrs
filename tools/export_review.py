"""Caller utility. Export only approved raw Git blobs into a new private directory."""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


def git(*args):
    return subprocess.check_output(["git", "--no-replace-objects", *args])


def validate(path):
    for part in path.split("/"):
        if (not re.fullmatch(r"[A-Za-z0-9._+@ -]+", part)
                or part.endswith((" ", ".")) or part.lower() == ".git"):
            raise ValueError(f"unsafe path {path!r}")


def export(base, head, allowed, parent):
    if not allowed:
        raise ValueError("specify approved files or directories")
    for path in allowed:
        validate(path)
    repo = Path(os.fsdecode(git("rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()
    parent = parent.resolve(strict=True)
    if parent == repo or repo in parent.parents:
        raise ValueError("choose a private parent outside the checkout")
    root = Path(tempfile.mkdtemp(dir=parent, prefix="review-"))
    try:
        matched = {}
        trees = []
        for label, rev in (("base", base), ("head", head)):
            if (not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", rev)
                    or git("rev-parse", "--verify", rev + "^{commit}").strip() != rev.encode()):
                raise ValueError("use full commit IDs")
            tree = {}
            trees.append(tree)
            dest = root / label
            dest.mkdir()
            for row in git("ls-tree", "--full-tree", "-rz", rev).split(b"\0"):
                if not row:
                    continue
                meta, raw = row.split(b"\t", 1)
                name = os.fsdecode(raw)
                hits = {p for p in allowed if name == p or name.startswith(p + "/")}
                if not hits:
                    continue
                for approved in hits:
                    kind = "file" if name == approved else "directory"
                    if matched.setdefault(approved, kind) != kind:
                        raise ValueError(f"approved path changed type: {approved!r}")
                validate(name)
                mode, kind, oid = meta.split()
                if mode not in (b"100644", b"100755") or kind != b"blob":
                    raise ValueError(f"unsupported entry {name!r}")
                path = dest / name
                path.parent.mkdir(parents=True, exist_ok=True)
                with path.open("xb") as out:
                    out.write(git("cat-file", "blob", oid.decode()))
                tree[name] = (mode.decode(), oid, path.stat().st_size)
        if set(allowed) != set(matched):
            raise ValueError("a requested path is absent from both commits")
        before, after = trees
        lines = [f"Compare ../base ({base}) with . ({head}).",
                 "Read and send only exported files and this scope.",
                 "Report only changes listed below. Use paths relative to head.",
                 "Use diff -u on individual pairs. Read additions and deletions directly.",
                 "Each column gives the Git mode and byte count or indicates absence."]
        for name in sorted(before.keys() | after.keys()):
            if before.get(name) != after.get(name):
                def describe(tree):
                    return f"{tree[name][0]} {tree[name][2]}" if name in tree else "absent"
                lines.append(f"{describe(before)} -> {describe(after)}  {name}")
        (root / "scope.md").write_text("\n".join(lines) + "\n")
        return root
    except BaseException:
        shutil.rmtree(root)
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base")
    parser.add_argument("head")
    parser.add_argument("parent", type=Path)
    parser.add_argument("paths", nargs="+")
    args = parser.parse_args()
    print(export(args.base, args.head, args.paths, args.parent))
