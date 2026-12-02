import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
MIRROR_SHA = "a" * 40
TAG_OBJECT = "b" * 40
ROUTE = "/api/v1/client-events/cli-report"
SPEC = {"paths": {ROUTE: {"post": {}}}}


@unittest.skipUnless((ROOT / "scripts/ci/check_stable_cli.py").is_file(), "requires the app repository")
class ReleaseTagTests(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory(prefix="release-tag-test-")
        self.addCleanup(workspace.cleanup)
        self.repo = Path(workspace.name)
        self.commands = self.repo / "commands"
        self.commands.mkdir()
        for path in (
            "cli/scripts/release-tag.sh",
            "cli/scripts/release-signing.sh",
            "scripts/ci/check_stable_cli.py",
        ):
            target = self.repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, target)
        self.git("init", "--quiet")
        self.git("config", "user.email", "fixture@example.com")
        self.git("config", "user.name", "Fixture")
        self.git("remote", "add", "origin", str(self.repo))
        self.spec = self.repo / "backend/spec.json"
        self.spec.parent.mkdir()
        (self.repo / "rust-toolchain.toml").touch()
        self.write_tool(
            "cargo",
            'mkdir -p "$CARGO_TARGET_DIR/release"\n'
            'touch "$CARGO_TARGET_DIR/release/libtoon_rs.so" "$CARGO_TARGET_DIR/release/libtoon_rs.dylib"\n',
        )
        self.write_tool("pt-work", 'shift 2\nexec "$@"\n')
        self.write_tool(
            "uv",
            'mkdir -p "$UV_PROJECT_ENVIRONMENT/bin"\n'
            'cp "${0%/*}/snapshot-python" "$UV_PROJECT_ENVIRONMENT/bin/python"\n',
        )
        self.write_tool(
            "snapshot-python",
            'test -z "${SERVICE_TOKEN:-}"\n'
            'for destination; do :; done\n'
            'cp spec.json "$destination"\n',
        )
        self.write_tool(
            "gh",
            f'''set -eu
case "$4" in
  *"Cargo.toml?ref={MIRROR_SHA}")
    printf '[package]\\nversion = "%s"\\n' "$TEST_VERSION"
    ;;
  *"cloudthinker-cli.json?ref={MIRROR_SHA}")
    echo '{json.dumps(SPEC)}'
    ;;
  */git/tags)
    printf '%s\\n' "$*" >> "$TAG_WRITES"
    echo '{TAG_OBJECT}'
    ;;
  */git/refs)
    printf '%s\\n' "$*" >> "$TAG_WRITES"
    ;;
  *) exit 1 ;;
esac
''',
        )
        self.tag_writes = self.repo / "tag-writes"

    def write_tool(self, name: str, body: str):
        tool = self.commands / name
        tool.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + body)
        tool.chmod(0o755)

    def git(self, *args: str):
        subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True)

    def app_release(self, tag: str, has_route: bool):
        self.spec.write_text(json.dumps(SPEC if has_route else {"paths": {}}))
        self.git("add", "backend/spec.json", "rust-toolchain.toml")
        self.git("commit", "--quiet", "--allow-empty", "-m", tag)
        self.git("tag", tag)

    def publish(self, version: str, *flags: str):
        return subprocess.run(
            ["bash", "cli/scripts/release-tag.sh", *flags, f"v{version}", MIRROR_SHA],
            cwd=self.repo,
            env={
                **os.environ,
                "PATH": f"{self.commands}{os.pathsep}{os.environ['PATH']}",
                "SERVICE_TOKEN": "must not reach the archived app",
                "TAG_WRITES": str(self.tag_writes),
                "TEST_VERSION": version,
            },
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_stable_tag_waits_for_the_route_on_a_stable_app_release(self):
        self.app_release("0.34.17", False)
        self.app_release("0.35.0-selfhost.k61h.1", True)
        blocked = self.publish("0.13.8")
        self.assertNotEqual(blocked.returncode, 0)
        self.assertEqual(
            blocked.stderr,
            f"App 0.34.17 is missing POST {ROUTE}. Wait for the next app release or backport it.\n",
        )
        self.assertFalse(self.tag_writes.exists())
        self.app_release("0.34.18", True)
        checked = self.publish("0.13.8", "--check")
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertIn("App 0.34.18", checked.stdout)
        self.assertFalse(self.tag_writes.exists())
        published = self.publish("0.13.8")
        self.assertEqual(published.returncode, 0, published.stderr)
        calls = self.tag_writes.read_text().splitlines()
        self.assertEqual(len(calls), 2)
        self.assertIn(f"object={MIRROR_SHA}", calls[0])
        self.assertIn("ref=refs/tags/v0.13.8", calls[1])
        self.assertIn(f"sha={TAG_OBJECT}", calls[1])

    def test_prerelease_does_not_require_an_app_release(self):
        self.app_release("0.35.0-selfhost.k61h.1", True)
        checked = self.publish("0.13.9-dev.1", "--check")
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertFalse(self.tag_writes.exists())

    def test_snapshot_build_failure_blocks_the_tag(self):
        self.app_release("0.34.18", True)
        self.write_tool("cargo", "echo 'Native build failed.' >&2\nexit 2\n")
        blocked = self.publish("0.13.8")
        self.assertEqual(blocked.returncode, 2)
        self.assertIn("Native build failed.", blocked.stderr)
        self.assertIn("Could not read the API from app 0.34.18.", blocked.stderr)
        self.assertFalse(self.tag_writes.exists())


if __name__ == "__main__":
    unittest.main()
