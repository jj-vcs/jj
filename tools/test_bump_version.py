"""Tests for the version bump tool in bump_version.py.

Run with `uv run python tools/test_bump_version.py`.
"""

from __future__ import annotations

import contextlib
import io
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest import mock

import bump_version

# Other versions equal to the old version must be left alone. jj-util is
# written as its own table.
CARGO_TOML = textwrap.dedent(
    """\
    [workspace.package]
    version = "0.48.0"

    [workspace.dependencies]
    anyhow = "0.48.0"
    jj-cli = { path = "cli", version = "0.48.0" }
    jj-lib = { path = "lib", version = "0.48.0", default-features = false }

    [workspace.dependencies.jj-util]
    path = "util"
    version = "0.48.0"

    [workspace.metadata.other]
    version = "0.48.0"
    """
)

BUMPED_CARGO_TOML = textwrap.dedent(
    """\
    [workspace.package]
    version = "0.49.0"

    [workspace.dependencies]
    anyhow = "0.48.0"
    jj-cli = { path = "cli", version = "0.49.0" }
    jj-lib = { path = "lib", version = "0.49.0", default-features = false }

    [workspace.dependencies.jj-util]
    path = "util"
    version = "0.49.0"

    [workspace.metadata.other]
    version = "0.48.0"
    """
)


class BumpVersionTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.cargo_toml = root / "Cargo.toml"
        self.cargo_toml.write_text(CARGO_TOML)
        # Stands in for `cargo check`.
        self.run = mock.Mock()
        for target, name, value in (
            (bump_version, "REPO_ROOT", root),
            (bump_version, "CARGO_TOML", self.cargo_toml),
            (bump_version.subprocess, "run", self.run),
        ):
            patcher = mock.patch.object(target, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def main(self, version):
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(
            io.StringIO()
        ) as stderr:
            return bump_version.main([version]), stderr.getvalue()

    def test_bumps_only_jj_versions(self):
        self.assertEqual(self.main("0.49.0"), (0, ""))
        self.assertEqual(self.cargo_toml.read_text(), BUMPED_CARGO_TOML)
        self.run.assert_called_once()

    def test_jj_crate_at_other_version_fails_without_changes(self):
        # Cargo would accept the stale `^0.48.0` requirement for 0.48.1.
        text = CARGO_TOML.replace(
            'jj-cli = { path = "cli", version = "0.48.0" }',
            'jj-cli = { path = "cli", version = "0.47.0" }',
        )
        self.cargo_toml.write_text(text)
        status, stderr = self.main("0.48.1")
        self.assertEqual(status, 1)
        self.assertIn("jj-cli", stderr)
        self.assertEqual(self.cargo_toml.read_text(), text)
        self.run.assert_not_called()

    def test_rerun_after_cargo_check_fails(self):
        self.run.side_effect = subprocess.CalledProcessError(1, ["cargo", "check"])
        self.assertEqual(self.main("0.49.0")[0], 1)

        self.run.side_effect = None
        self.assertEqual(self.main("0.49.0"), (0, ""))
        self.assertEqual(self.cargo_toml.read_text(), BUMPED_CARGO_TOML)
        self.assertEqual(self.run.call_count, 2)


if __name__ == "__main__":
    unittest.main()
