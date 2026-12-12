"""Write a caller assertion for immutable review inputs to stdout."""
import hashlib
import json
from pathlib import Path
import argparse
import stat


def inventory(root):
    files = {}
    for path in sorted(root.rglob("*")):
        meta = path.lstat()
        if stat.S_ISDIR(meta.st_mode):
            continue
        if not stat.S_ISREG(meta.st_mode):
            raise ValueError(f"expected regular file: {path}")
        digest = hashlib.sha256()
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(65536), b""):
                digest.update(chunk)
        files[path.relative_to(root).as_posix()] = {
            "sha256": digest.hexdigest(),
            "stamp": [meta.st_dev, meta.st_ino, meta.st_size, meta.st_ctime_ns],
        }
    return files


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision", help="full target commit ID verified by the caller")
    parser.add_argument("input", type=Path)
    args = parser.parse_args()
    print(json.dumps(dict(revision=args.revision, files=inventory(args.input))))
