"""Run from the checkout with python3 tests/export_review.py."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "tools/export_review.py"


class Snapshot(unittest.TestCase):
    def test_only_approved_blobs(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()

            def git(*args):
                return subprocess.check_output(["git", "-c", "commit.gpgsign=false", "-c", "user.name=test",
                                                "-c", "user.email=test@example.org",
                                                *args], cwd=repo).decode().strip()

            git("init", "-q")
            (repo / "crates").mkdir()
            (repo / "crates/file").write_text("before")
            (repo / "crates-extra").write_text("private")
            (repo / "link").symlink_to("crates-extra")
            (repo / "approved").write_text("public")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            (repo / "crates/file").write_text("after")
            (repo / "approved").unlink()
            (repo / "approved").mkdir()
            (repo / "approved/private").write_text("private")
            git("add", ".")
            git("commit", "-qam", "head")
            head = git("rev-parse", "HEAD")
            (repo / "crates/file").write_text("dirty")

            def run(*paths):
                return subprocess.run([sys.executable, SCRIPT, base, head, tmp, *paths],
                                      cwd=repo, capture_output=True, text=True)

            result = run("crates")
            self.assertEqual(result.returncode, 0, result.stderr)
            root = Path(result.stdout.strip())
            self.assertEqual((root / "base/crates/file").read_text(), "before")
            self.assertEqual((root / "head/crates/file").read_text(), "after")
            self.assertEqual(len(list(root.rglob("*"))), 7)
            self.assertNotIn("extra", (root / "scope.md").read_text())
            for path in ["approved", "link", "../", "/tmp", ".git", "*", "missing", "crates/../link"]:
                self.assertNotEqual(run("crates", path).returncode, 0)
            self.assertEqual(list(Path(tmp).resolve().glob("review-*")), [root])


if __name__ == "__main__":
    unittest.main()
