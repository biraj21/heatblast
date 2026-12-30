#!/usr/bin/env python3
"""Releases a new version: asks which, then commits, tags and pushes it, and
GitHub does the rest (docs/release.md). Run it on main, after merging.

    python3 scripts/release.py
"""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUNS = "https://github.com/biraj21/heatblast/actions/workflows/release.yml"


def run(*command: str) -> str:
    """What `command` prints. What it says went wrong is shown as it is."""
    done = subprocess.run(
        command, cwd=ROOT, check=True, stdout=subprocess.PIPE, encoding="utf-8"
    )
    return done.stdout.rstrip()


def replace(file: str, old: str, new: str) -> None:
    path = ROOT / file
    text = path.read_text(encoding="utf-8")
    if text.count(old) != 1:
        sys.exit(f"{file} should have {old!r} once.")
    path.write_text(text.replace(old, new), encoding="utf-8")


def choose(current: str) -> str:
    """Asks for the next version. Anything but one of the words cancels."""
    major, minor, patch = map(int, current.split("."))
    versions = {
        "patch": f"{major}.{minor}.{patch + 1}",
        "minor": f"{major}.{minor + 1}.0",
        "major": f"{major + 1}.0.0",
    }
    choices = ", ".join(f"{word} {version}" for word, version in versions.items())
    answer = input(f"\nRelease {choices}? Type the word, or Enter to cancel: ")
    if answer.strip() not in versions:
        sys.exit("Nothing was released.")
    return versions[answer.strip()]


def main() -> None:
    if run("git", "branch", "--show-current") != "main":
        sys.exit("Releases are made from main.")
    if changes := run("git", "status", "--porcelain"):
        sys.exit(f"Commit or remove these first:\n{changes}")
    run("git", "fetch", "--quiet", "--tags", "origin", "main")
    start = run("git", "rev-parse", "HEAD")
    if start != run("git", "rev-parse", "FETCH_HEAD"):
        sys.exit("main isn't the same as GitHub's. Pull or push first.")

    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    current = re.search(r'^version = "(\d+\.\d+\.\d+)"$', cargo, re.MULTILINE)[1]
    print(f"The last version is {current}. Since then:\n")
    print(run("git", "log", "--format=  %s", f"v{current}..HEAD"))
    print("\nPeople will see, from CHANGELOG.md:\n")
    print(run("scripts/release-notes.sh", "Next"))

    version = choose(current)
    tag = f"v{version}"
    if run("git", "tag", "--list", tag):
        sys.exit(f"{tag} exists already.")
    try:
        old, new = f'version = "{current}"', f'version = "{version}"'
        replace("Cargo.toml", f"\n{old}\n", f"\n{new}\n")
        name = 'name = "heatblast"\n'
        replace("Cargo.lock", name + old, name + new)
        replace("CHANGELOG.md", "\n## Next\n", f"\n## {version}\n")
        run("git", "commit", "--quiet", "--all", "-m", f"chore: release {version}")
        run("git", "tag", tag)
        # Both or neither.
        run("git", "push", "--quiet", "--atomic", "origin", "main", tag)
    except BaseException:
        # There was nothing uncommitted, so this only undoes the above.
        run("git", "reset", "--quiet", "--hard", start)
        if run("git", "tag", "--list", tag):
            run("git", "tag", "--delete", tag)
        print("Nothing was released, and main is as it was.", file=sys.stderr)
        raise
    print(f"\nGitHub is building {version}: {RUNS}")


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"`{' '.join(error.cmd)}` failed.")
    except (KeyboardInterrupt, EOFError):
        sys.exit("\nStopped.")
