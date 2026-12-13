"""Run from the checkout with python3 tests/export_review.py."""
from io import BytesIO
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / "tools/export_review.py"


class Snapshot(unittest.TestCase):
    def test_invalid_batch_response(self):
        copy_blob = runpy.run_path(str(SCRIPT))["copy_blob"]
        oid = b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        for response in (b"", b"missing\n", b"0"*40 + b" blob 0\n\n",
                         oid + b" tree 0\n\n", oid + b" blob 0\n",
                         oid + b" blob 2\na", oid + b" blob 1\na\n",
                         oid + b" blob 0\nx"):
            with self.subTest(response=response), self.assertRaises(ValueError):
                copy_blob(BytesIO(response), oid, BytesIO())

    def test_batch_exit_and_extra_output(self):
        write_trees = runpy.run_path(str(SCRIPT))["write_trees"]
        for code, extra in [(1, b""), (0, b"extra")]:
            with tempfile.TemporaryDirectory() as tmp, patch("subprocess.Popen") as popen:
                batch = popen.return_value.__enter__.return_value
                batch.stdout = BytesIO(extra)
                batch.wait.return_value = code
                with self.assertRaises(ValueError):
                    write_trees(Path(tmp), [{}, {}])
                popen.assert_called_once_with(["git", "--no-replace-objects", "cat-file", "--batch"],
                                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)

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
            binary = b"\0\n\xff" * 50000
            (repo / "crates/binary").write_bytes(binary)
            (repo / "crates/empty").touch()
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
            for label in ("base", "head"):
                self.assertEqual((root / label / "crates/binary").read_bytes(), binary)
                self.assertEqual((root / label / "crates/empty").read_bytes(), b"")
            self.assertEqual(len(list(root.rglob("*"))), 11)
            self.assertNotIn("extra", (root / "scope.md").read_text())
            for path in ["approved", "link", "../", "/tmp", ".git", "*", "missing", "crates/../link"]:
                self.assertNotEqual(run("crates", path).returncode, 0)
            self.assertEqual(list(Path(tmp).resolve().glob("review-*")), [root])


if __name__ == "__main__":
    unittest.main()
