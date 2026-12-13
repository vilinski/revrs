"""Exercise the actual offline reviewer with the local Docker daemon."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

REVRS = Path(__file__).resolve().parents[1] / "target/debug/revrs"
DOCKER = ["docker", "--host", "unix:///var/run/docker.sock"]
BASE = "alpine@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf"

# Only the probe path crosses the boundary. The host file and its contents stay outside.
REVIEWER = r"""#!/bin/sh
set -eu
test "$(id -u)" = 65534
test -z "${HOST_CANARY-}"
test ! -e /var/run/docker.sock
test "$(ls /sys/class/net)" = lo
test -r /etc/alpine-release
test ! -e /tmp/host-only
if cat 'HOST_FILE' 2>/dev/null; then exit 3; fi
if (echo changed > 'HOST_FILE') 2>/dev/null; then exit 3; fi
if (echo changed > /tmp/inside) 2>/dev/null; then exit 3; fi
data=$(cat; printf x)
data=${data%x}
hash=$(printf '%s' "$data" | sha256sum | cut -d' ' -f1)
case "$data" in
    crash*) echo '[]'; exit 1 ;;
    invalid*) echo '[{}]'; exit 0 ;;
    large*) head -c 4194305 /dev/zero; exit 0 ;;
    partial*) hash=bad ;;
esac
printf '{"patch_sha256":"%s","findings":' "$hash"
printf '%s' "$data" | awk '
    /^\+.*\.unwrap\(\)/ && !found {
        printf "[{\"patch_line\":%d,\"description\":\"Missing input can panic.\"}]", NR
        found = 1
    }
    END { if (!found) print "[]" }
'
echo '}'
"""


class Offline(unittest.TestCase):
    def review(self, image, patch, code):
        result = subprocess.run([REVRS, "offline", "--image", image], input=patch,
                                env=dict(os.environ, HOST_CANARY="private", DOCKER_HOST="tcp://invalid:1"),
                                text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, code, result.stderr)
        if code == 2:
            self.assertEqual(result.stdout, "")
            return
        return json.loads(result.stdout)["findings"]

    def test_isolation(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = Path(tmp) / "host-only"
            host.write_text("original")
            context = Path(tmp) / "image"
            context.mkdir()
            reviewer = context / "reviewer"
            reviewer.write_text(REVIEWER.replace("HOST_FILE", str(host)))
            reviewer.chmod(0o755)
            for extra in ("", "VOLUME /extra", "ENV TEST_SETTING=forbidden"):
                (context / "Dockerfile").write_text(
                    f"FROM {BASE}\nLABEL probe={context.parent.name}\nCOPY reviewer /reviewer\n"
                    + extra + "\n")
                image = subprocess.check_output(
                    [*DOCKER, "build", "--pull=false", "--network=none", "-q", "."],
                    timeout=60, cwd=context, env=dict(os.environ, BUILDX_CONFIG=tmp), text=True).strip()
                self.addCleanup(subprocess.check_call, [*DOCKER, "image", "rm", "--no-prune", image])
                if extra:
                    self.review(image, "clean\n", 2)
                    continue
                patch = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-input.unwrap()\n+input?\n"
                self.assertEqual(self.review(image, patch, 0), [])
                self.assertEqual(self.review(image, patch.replace("input?", "data.unwrap()"), 1),
                                 [{"patch_line": 5, "description": "Missing input can panic."}])
                for line in ("crash", "invalid", "large", "partial"):
                    self.review(image, line + "\n", 2)
            self.assertEqual(host.read_text(), "original")
            self.review("sha256:" + "0" * 64, "clean\n", 2)
            self.review("alpine:3", "clean\n", 2)


if __name__ == "__main__":
    unittest.main()
