"""Bump the version of the jj-* crates for a release.

Replaces the old version with the new one in `workspace.package.version` and
in the `version` of each `jj-*` crate in `workspace.dependencies` in
Cargo.toml, then runs `cargo check` to update Cargo.lock. Other versions are
left alone, since an unrelated dependency may have the same version number.
Fails without changing anything if a `jj-*` crate isn't at the old version.

Run with `uv run bump-version <new version>`. The command is defined in
pyproject.toml.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path

import tomlkit

# uv installs the project in editable mode, so this is the source checkout:
# <repo>/tools/bump_version.py.
REPO_ROOT = Path(__file__).resolve().parents[1]
CARGO_TOML = REPO_ROOT / "Cargo.toml"

VERSION_RE = re.compile(r"\d+\.\d+\.\d+")


class BumpError(Exception):
    pass


def version_arg(text: str) -> str:
    """Accepts a version like `0.46.0`, or its tag name like `v0.46.0`."""
    version = text[1:] if text.startswith("v") else text
    if not VERSION_RE.fullmatch(version):
        raise argparse.ArgumentTypeError(f"version must look like X.Y.Z, got {text!r}")
    return version


def bump_cargo_toml(text: str, new: str) -> tuple[str, str]:
    """Returns the text of Cargo.toml with the jj-* crates bumped to `new`, and
    the old version."""
    doc = tomlkit.parse(text)
    workspace = doc["workspace"]
    old = str(workspace["package"]["version"])
    workspace["package"]["version"] = new
    for name, dependency in workspace["dependencies"].items():
        if not name.startswith("jj-"):
            continue
        # Otherwise the crate would be left behind, and Cargo doesn't always
        # notice: `^0.48.0` also accepts 0.48.1.
        version = dependency.get("version")
        if version != old:
            raise BumpError(
                f"{CARGO_TOML.name}: expected {name} at version {old}, got {version}"
            )
        dependency["version"] = new
    return tomlkit.dumps(doc), old


def bump_version(new: str) -> str:
    """Bumps the version in Cargo.toml and Cargo.lock. Returns the old version.

    Running it again with the same version finishes a run whose `cargo check`
    failed."""
    text, old = bump_cargo_toml(CARGO_TOML.read_text(encoding="utf-8"), new)
    CARGO_TOML.write_text(text, encoding="utf-8")
    print(f"Changed {old} to {new} in {CARGO_TOML.name}.")

    # Update Cargo.lock
    subprocess.run(["cargo", "check"], cwd=REPO_ROOT, check=True)
    return old


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "version", type=version_arg, help="the new version, e.g. 0.46.0 or v0.46.0"
    )
    args = parser.parse_args(argv)
    try:
        old = bump_version(args.version)
    except BumpError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as e:
        print(f"error: `{' '.join(e.cmd)}` failed", file=sys.stderr)
        return 1
    print(f"Bumped the jj-* crates from {old} to {args.version}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
