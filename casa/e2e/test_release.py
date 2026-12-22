"""Whether an engine may be published, and whether an archive gets tried at all.

No house here. GitHub is a small script that answers, with jq, what a test wrote down for it.
"""
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

CASA = Path(__file__).resolve().parents[1]
KINDS = ["aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
MAC = KINDS[0]
WORKFLOW = ".github/workflows/casa-engine.yml"
NO_COMMIT = "0" * 40

# `gh api <address> --jq <question>`, and nothing else.
GH = """#!/bin/bash
[ "$1" = api ] && [ "$3" = --jq ] && [ $# -eq 4 ] || { echo "these tests know no: gh $*" >&2; exit 1; }
case "$2" in
  'repos/{owner}/{repo}/actions/runs/123/jobs?per_page=100') exec jq -r "$4" "$GH_SAYS/jobs.json" ;;
  'repos/{owner}/{repo}/actions/runs/123') exec jq -r "$4" "$GH_SAYS/run.json" ;;
  *) echo "these tests know no: gh $*" >&2; exit 1 ;;
esac
"""


def said(*args, **more):
    return subprocess.run(list(map(str, args)), capture_output=True, text=True, **more)


class Release(unittest.TestCase):
    def needs(self, program):
        if shutil.which(program):
            return
        # Where the engine is built for others, a test that did not run is a test that failed.
        if os.environ.get("GITHUB_ACTIONS"):
            self.fail(f"there is no {program} here")
        self.skipTest(f"there is no {program} here")

    def setUp(self):
        head = said("git", "-C", CASA, "rev-parse", "HEAD")
        if head.returncode:
            self.skipTest("both scripts ask git which commit this is, and this is no checkout")
        self.commit = head.stdout.strip()
        self.version = re.search(r'^version = "(.*)"', (CASA.parent / "Cargo.toml").read_text(), re.M)[1]
        self.folder = Path(tempfile.mkdtemp(prefix="cl")).resolve()
        self.addCleanup(shutil.rmtree, self.folder, ignore_errors=True)
        self.dist = self.folder / "dist"
        self.dist.mkdir()
        self.built_from(self.commit)

    def archive(self, kind):
        return self.dist / f"casa-engine-{self.version}-{kind}.tar.gz"

    def built_from(self, commit):
        (self.dist / "RELEASE-INFO").write_text(f"{commit} casa-engine {self.version}\n")


class MayPublish(Release):
    def setUp(self):
        super().setUp()
        self.needs("jq")
        for kind in KINDS:
            self.archive(kind).write_text(f"what a house on {kind} would get\n")
        tools = self.folder / "bin"
        tools.mkdir()
        (tools / "gh").write_text(GH)
        (tools / "gh").chmod(0o755)
        self.env = {**os.environ, "PATH": f"{tools}:{os.environ['PATH']}", "GH_SAYS": str(self.folder)}
        self.github_says("completed success")

    def github_says(self, its_own_try, workflow=WORKFLOW, commit=None):
        """What run 123 was, and how the try on GitHub's Mac with Apple silicon went (None: it has no such job)."""
        jobs = [
            {"name": "build (x86_64-apple-darwin, macos-15-intel)", "status": "completed", "conclusion": "success"},
            {"name": "for-apple-silicon", "status": "completed", "conclusion": "success"},
        ]
        if its_own_try:
            status, _, conclusion = its_own_try.partition(" ")
            jobs.append({"name": "on-apple-silicon", "status": status, "conclusion": conclusion or None})
        (self.folder / "jobs.json").write_text(json.dumps({"total_count": len(jobs), "jobs": jobs}))
        run = {"id": 123, "path": workflow, "head_sha": commit or self.commit, "status": "completed"}
        (self.folder / "run.json").write_text(json.dumps(run))

    def print_of(self, kind):
        return hashlib.sha256(self.archive(kind).read_bytes()).hexdigest()

    def may(self, tried="", run="123"):
        return said("bash", CASA / "may-publish.sh", run, self.dist, tried, env=self.env, timeout=60)

    def yes(self, done, by):
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn(f"The one for Apple silicon was tried by {by}", done.stdout)
        sums = (self.dist / "SHA256SUMS").read_text().splitlines()
        wanted = sorted(f"{self.print_of(kind)}  {self.archive(kind).name}" for kind in KINDS)
        self.assertEqual(sorted(sums), wanted, "what the installer checks an archive against")

    def no(self, done, why):
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("::error::", done.stdout)
        self.assertIn(why, done.stdout)
        self.assertNotIn("May be published", done.stdout)

    def test_what_github_tried_on_a_mac_of_its_own(self):
        self.yes(self.may(), "GitHub")
        self.yes(self.may(self.print_of(MAC)), "GitHub")

    def test_github_had_no_mac_and_nobody_tried(self):
        self.github_says("completed cancelled")
        done = self.may()
        self.no(done, "nobody has tried")
        self.assertIn("casa/try-archive.sh", done.stdout, "it says what to do about it")

    def test_github_had_no_mac_and_one_of_ours_tried(self):
        self.github_says("completed cancelled")
        self.yes(self.may(self.print_of(MAC)), "us")

    def test_what_was_tried_is_another_archive(self):
        other = self.print_of(KINDS[1])
        self.github_says("completed cancelled")
        self.no(self.may(other), "another archive")
        self.github_says("completed success")
        self.no(self.may(other), "another archive")

    def test_it_did_not_hold_on_githubs_mac(self):
        self.github_says("completed failure")
        self.no(self.may(), "did not hold")
        self.no(self.may(self.print_of(MAC)), "did not hold")

    def test_github_has_not_ended_its_try(self):
        for its_own_try in ("in_progress", "queued", None):
            with self.subTest(its_own_try):
                self.github_says(its_own_try)
                self.no(self.may(self.print_of(MAC)), "has not ended")

    def test_another_commit_or_another_workflow(self):
        self.github_says("completed success", commit=NO_COMMIT)
        self.no(self.may(), "did not build this commit")
        self.github_says("completed success", workflow=".github/workflows/release.yml")
        self.no(self.may(), "did not build this commit")
        self.github_says("completed success")
        self.built_from(NO_COMMIT)
        self.no(self.may(), "RELEASE-INFO names another commit")

    def test_not_all_four_and_more_than_four(self):
        linux = self.archive(KINDS[2])
        kept = linux.read_text()
        linux.unlink()
        self.no(self.may(), f"no archive for {KINDS[2]}")
        linux.write_text(kept)
        self.archive("riscv64gc-unknown-linux-gnu").write_text("a fifth\n")
        self.no(self.may(), "Four archives belong together")

    def test_what_is_no_number(self):
        for run in ("", "latest", "12 3", "123; true", "../123"):
            with self.subTest(run):
                self.no(self.may(run=run), "A run has a number")


class TryArchive(Release):
    """Only where it refuses. That it tries is what every build does with it."""

    def setUp(self):
        super().setUp()
        self.needs("rustc")
        self.here = re.search(r"^host: (.*)$", said("rustc", "-vV", cwd=CASA).stdout, re.M)[1]

    def try_it(self):
        return said("bash", CASA / "try-archive.sh", self.dist, timeout=900)

    def test_no_archive_for_this_computer(self):
        self.archive("riscv64gc-unknown-linux-gnu").write_text("for another computer\n")
        done = self.try_it()
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(f"no archive for this computer ({self.here})", done.stderr)

    def test_an_archive_of_another_commit(self):
        self.archive(self.here).write_text("no tests were run for this one\n")
        self.built_from(NO_COMMIT)
        done = self.try_it()
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(f"The archive is of {NO_COMMIT}. This folder is at {self.commit}", done.stderr)
        self.assertNotIn("Tried on", done.stdout)


if __name__ == "__main__":
    unittest.main()
