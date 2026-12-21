"""Exercise the Codex pin lookup, installer download, and version smoke checks."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import textwrap
import unittest


ROOT = Path(__file__).resolve().parents[2]
IMAGE = Path("docker/session/Dockerfile")
WORKFLOW = ROOT / ".github/workflows/harness-pins.yml"
PRIMARY = "https://releases.openai.com/codex"
GITHUB = "https://api.github.com/repos/openai/codex/releases"
LATEST = (f"{PRIMARY}/channels/latest", f"{GITHUB}/latest")
VERSION = "0.177.4"
MANIFESTS = (f"{PRIMARY}/releases/{VERSION}/release.json", f"{GITHUB}/tags/rust-v{VERSION}")
ASSETS = (f"{PRIMARY}/releases/{VERSION}/install.sh", "https://github.com/fixture/install.sh")

CURL = r"""#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

fixtures = Path(os.environ["FIXTURES"])
args = sys.argv[1:]
url = next(arg for arg in args if arg.startswith("https://"))
with (fixtures / "requests").open("a") as log:
    print(url, file=log)
body, status = json.loads((fixtures / "responses").read_text()).get(url, ["", 22])
output = next((args[i + 1] for i, arg in enumerate(args) if arg in ("-o", "--output")), None)
if output:
    Path(output).write_text(body)
else:
    sys.stdout.write(body)
sys.exit(status)
"""


def release(asset, source):
    script = textwrap.dedent(rf"""
        set -eu
        test "$CODEX_NON_INTERACTIVE" = 1
        test "$1" = --release
        printf '%s\n' '{source}' > installed-from
        mkdir -p "$CODEX_INSTALL_DIR"
        printf '#!/bin/sh\necho "codex-cli %s"\n' "$2" > "$CODEX_INSTALL_DIR/codex"
        chmod +x "$CODEX_INSTALL_DIR/codex"
        cp "$CODEX_INSTALL_DIR/codex" "$CODEX_INSTALL_DIR/codex-code-mode-host"
        """).lstrip()
    digest = hashlib.sha256(script.encode()).hexdigest()
    manifest = {
        "assets": [{"name": "install.sh", "browser_download_url": asset, "digest": f"sha256:{digest}"}]
    }
    return (json.dumps(manifest), 0), (script, 0)


class CodexReleaseTests(unittest.TestCase):
    def setUp(self):
        # The installer creates executable fixtures. /tmp can be mounted noexec.
        scratch = tempfile.TemporaryDirectory(dir=ROOT, prefix=".codex-release-test-")
        self.addCleanup(scratch.cleanup)
        self.scratch = Path(scratch.name)
        self.bin = self.scratch / "bin"
        self.bin.mkdir()
        curl = self.bin / "curl"
        curl.write_text(CURL)
        curl.chmod(0o755)
        self.env = dict(os.environ, FIXTURES=scratch.name, TMPDIR=scratch.name)
        self.requests = self.scratch / "requests"

    def bash(self, script, *args, **env):
        return subprocess.run(
            ["bash", "-c", 'export PATH="$FIXTURES/bin:$PATH"\n' + script, "fixture", *args],
            cwd=self.scratch, env=self.env | env, text=True, capture_output=True, timeout=10,
        )

    def serve(self, responses):
        self.requests.write_text("")
        (self.scratch / "responses").write_text(json.dumps(responses))

    def assert_requests(self, *urls):
        self.assertEqual(self.requests.read_text().splitlines(), list(urls))

    def rewrite(self):
        for pin in (IMAGE, Path("docker/native/Dockerfile"), Path("docker/native/test-image.sh"),
                    Path("loom-daemon/src/native_tools/provision.rs")):
            destination = self.scratch / pin
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / pin, destination)
        # Keep the fixture independent of either checked-in pin or npm.
        (self.scratch / IMAGE).write_text("ARG CODEX_VERSION=0.177.3\n")
        step = WORKFLOW.read_text().split("        id: rewrite\n        run: |\n", 1)[1]
        script = textwrap.dedent(step.split("\n      - name:", 1)[0])
        return self.bash("npm() { return 1; }\n" + script, GITHUB_OUTPUT=str(self.scratch / "output"))

    def install(self):
        # Docker folds RUN continuation lines before passing them to Bash.
        section = (ROOT / IMAGE).read_text().split("# --- OpenAI Codex CLI (native standalone installer", 1)[1]
        section = section.split("\nRUN ", 1)[1].split("\n\n", 1)[0].replace("\\\n", "")
        script = section.replace("/home/loom/", f"{self.scratch}/")
        return self.bash(
            'export PATH="$FIXTURES/.local/bin:$PATH"\n' + script,
            CODEX_VERSION=VERSION, CODEX_MIN_VERSION="0.146.0",
        )

    def test_pin_uses_primary_stable_version(self):
        self.serve({LATEST[0]: ('{"version":"v0.177.4"}', 0)})
        result = self.rewrite()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.scratch / IMAGE).read_text(), f"ARG CODEX_VERSION={VERSION}\n")
        self.assert_requests(LATEST[0])

    def test_pin_uses_fallback_after_partial_or_unusable_primary(self):
        for primary in [('{"tag_name":', 18), ('{"tag_name":', 0), ('{}', 0),
                        ('{"version":"0.177.4-alpha.1"}', 0)]:
            with self.subTest(primary=primary):
                self.serve({LATEST[0]: primary, LATEST[1]: ('{"tag_name":"rust-v0.177.4"}', 0)})
                result = self.rewrite()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((self.scratch / IMAGE).read_text(), f"ARG CODEX_VERSION={VERSION}\n")
                self.assert_requests(*LATEST)

    def test_pin_reports_both_sources_unavailable(self):
        self.serve({LATEST[0]: ("{}", 0)})
        result = self.rewrite()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Could not resolve a stable Codex release", result.stderr)
        self.assertEqual((self.scratch / IMAGE).read_text(), "ARG CODEX_VERSION=0.177.3\n")
        self.assert_requests(*LATEST)

    def test_installer_prefers_verified_primary(self):
        manifest, script = release(ASSETS[0], "OpenAI")
        self.serve({MANIFESTS[0]: manifest, ASSETS[0]: script})
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.scratch / "installed-from").read_text(), "OpenAI\n")
        self.assert_requests(MANIFESTS[0], ASSETS[0])

    def test_installer_fallback_uses_its_own_digest(self):
        primary_manifest, _ = release(ASSETS[0], "OpenAI")
        fallback_manifest, fallback_script = release(ASSETS[1], "GitHub")
        for manifest in [("", 22), ('{"assets":[]}', 0), primary_manifest]:
            with self.subTest(manifest=manifest):
                self.serve({MANIFESTS[0]: manifest, MANIFESTS[1]: fallback_manifest,
                            ASSETS[0]: ("partial installer", 22), ASSETS[1]: fallback_script})
                result = self.install()
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((self.scratch / "installed-from").read_text(), "GitHub\n")
                attempted = [ASSETS[0]] if manifest == primary_manifest else []
                self.assert_requests(MANIFESTS[0], *attempted, MANIFESTS[1], ASSETS[1])

    def test_installer_checksum_failure_is_fatal(self):
        primary_manifest, _ = release(ASSETS[0], "OpenAI")
        fallback_manifest, fallback_script = release(ASSETS[1], "GitHub")
        self.serve({MANIFESTS[0]: primary_manifest, ASSETS[0]: ("echo tampered > installed-from", 0),
                    MANIFESTS[1]: fallback_manifest, ASSETS[1]: fallback_script})
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FAILED", result.stdout)
        self.assertFalse((self.scratch / "installed-from").exists())
        self.assert_requests(MANIFESTS[0], ASSETS[0])

    def test_version_smoke_checks_require_success_and_version_stdout(self):
        smoke = (ROOT / "docker/session/test-image.sh").read_text()
        definitions = smoke.split("\n# 1. Architecture", 1)[0]
        probes = smoke.split("\n# 2. codex CLI", 1)[1].split("\n# 3. Start", 1)[0]
        fixture = r'''
            codex() {
                if [[ "$MODE" == failure ]]; then
                    echo 'error loading Codex 0.177.4 profile' >&2
                    return 42
                fi
                echo 'Codex warning 123.45.67' >&2
                echo "$VERSION_OUTPUT"
            }
            readlink() {
                echo "$RESOLVED_PATH"
            }
            export -f codex readlink
            docker() {
                while [[ "$1" != --entrypoint ]]; do shift; done
                local entrypoint="$2"
                shift 3
                "$entrypoint" "$@"
            }
        '''
        script = definitions + fixture + "\n# 2. codex CLI" + probes + '\nexit "$FAILURES"'
        standalone = "/home/loom/.codex/packages/standalone/releases/0.177.4-test/bin/codex"
        for mode, output, path, failures in [
            ("success", "codex-cli 0.177.4", standalone, 0),
            ("success", "codex-cli 0.177.4", "/home/loom/.codex-profile/bin/codex", 1),
            ("success", "error loading Codex 0.177.4 profile", standalone, 2),
            ("failure", "", standalone, 2),
        ]:
            with self.subTest(mode=mode, output=output, path=path):
                result = self.bash(
                    script, "fixture-image", MODE=mode, VERSION_OUTPUT=output, RESOLVED_PATH=path,
                )
                self.assertEqual(result.returncode, failures, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
