"""用临时文件与 GitHub 应答替身检查归档和发布门禁，不创建标签或发布。"""

from contextlib import redirect_stdout
import hashlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[2] / ".github/scripts"))
import packages


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.dist = self.root / "dist"
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()
        self.tag = f"v{packages.VERSION}"
        env = patch.dict(os.environ, GITHUB_REPOSITORY="example/project", GITHUB_SHA="tested",
                         GITHUB_REF=f"refs/tags/{self.tag}", GITHUB_RUN_ID="42", DEFAULT_BRANCH="main",
                         GITHUB_OUTPUT=str(self.root / "output"), RUNNER_TEMP=str(self.artifacts))
        env.start()
        self.addCleanup(env.stop)
        import publish
        self.release = publish
        self.linux = [f"wataru-{self.tag}-linux-{arch}.tar.gz" for arch in ("amd64", "arm64")]
        self.dmg = f"Wataru-{self.tag}-macos-arm64.dmg"
        self.mac = self.root / "notarized"
        self.mac.mkdir()
        self.write_pair(self.mac, self.dmg)
        output = redirect_stdout(io.StringIO())
        output.__enter__()
        self.addCleanup(output.__exit__, None, None, None)
        for kind in packages.CI:
            self.write_pair(self.root, packages.filename(kind))
            packages.prepare(kind, self.root)
        self.ci = self.root / "ci"
        packages.collect(self.artifacts, "42", self.ci)
        packages.prepare("checksums", self.ci)

    def write_pair(self, folder, name):
        (folder / name).write_bytes(name.encode())
        line = subprocess.check_output(["sha256sum", name], cwd=folder)
        (folder / (name + ".sha256")).write_bytes(line)

    def collect(self):
        packages.collect(self.artifacts, "42", self.dist, self.mac)

    def test_only_accepted_files_and_fresh_manifest(self):
        self.collect()
        for directory, names in ((self.ci, self.linux + [f"Wataru-{variant}-{self.tag}-macos-arm64.dmg"
                                                        for variant in ("local", "Loopback")]),
                                 (self.dist, self.linux + [self.dmg])):
            self.assertEqual({p.name for p in directory.iterdir()},
                             {"SHA256SUMS", *names, *(name + ".sha256" for name in names)})
            manifest = subprocess.check_output(["sha256sum", *names], cwd=directory)
            self.assertEqual((directory / "SHA256SUMS").read_bytes(), manifest)

    def test_missing_architecture_wrong_run_and_changed_commit(self):
        with self.assertRaises(FileNotFoundError):
            packages.collect(self.artifacts, "43", self.dist)
        with patch.dict(os.environ, GITHUB_SHA="other"), self.assertRaises(FileNotFoundError):
            self.collect()
        (self.artifacts / packages.artifact("linux-amd64", "42") / self.linux[0]).unlink()
        with self.assertRaises(SystemExit):
            self.collect()

    def test_tampering_or_substituting_a_development_image_fails(self):
        for path in (self.mac / self.dmg, self.mac / (self.dmg + ".sha256"),
                     self.artifacts / packages.artifact("checksums", "42") / "SHA256SUMS",
                     self.artifacts / packages.artifact("linux-arm64", "42") / self.linux[1]):
            original = path.read_bytes()
            path.write_bytes(b"modified")
            with self.subTest(path=path), self.assertRaises(SystemExit):
                self.collect()
            path.write_bytes(original)
        with self.assertRaises(SystemExit):
            packages.collect(self.artifacts, "42", self.dist, self.artifacts / packages.artifact("macos-arm64-local", "42"))

    def test_candidate_requires_approved_environments_and_trusted_ci(self):
        run = dict(head_repository=dict(full_name="example/project"), head_branch="main", event="push",
                   head_sha="tested", conclusion="success", id=42)
        rules = [dict(type="required_reviewers", reviewers=["reviewer"])]
        envs = [dict(name=name, protection_rules=rules) for name in ("macos-signing", "macos-notary", "github-release")]

        def candidate(**changes):
            results = [dict(sha="tested"), [[]], dict(environments=envs), dict(workflow_runs=[{**run, **changes}])]
            with patch.object(self.release, "api", side_effect=results):
                return self.release.candidate()

        self.assertEqual(candidate(), 42)
        for change in (dict(head_sha="other"), dict(event="pull_request"), dict(head_branch="feature"),
                       dict(conclusion="failure"), dict(head_repository=dict(full_name="example/fork"))):
            with self.subTest(change=change), self.assertRaises(SystemExit):
                candidate(**change)
        envs.pop()
        with self.assertRaises(SystemExit):
            candidate()

    def test_tag_mismatch_and_existing_release_or_draft_stop_before_writes(self):
        with patch.dict(os.environ, GITHUB_REF="refs/tags/v-other"), self.assertRaises(SystemExit):
            self.release.check_new()
        for responses in ([dict(sha="moved")], [dict(sha="tested"), [[], [dict(tag_name=self.tag)]]]):
            with patch.object(self.release, "api", side_effect=responses), self.assertRaises(SystemExit):
                self.release.publish(self.dist, "42")

    def test_only_publish_a_complete_draft_with_matching_remote_digests(self):
        self.collect()
        for corrupt in (True, False):
            assets = []
            published = []

            def upload(release_id, path):
                self.assertEqual(release_id, 17)
                digest = hashlib.sha256(path.read_bytes()).hexdigest()
                assets.append(dict(name=path.name, digest="sha256:" + digest, state="uploaded"))

            def api(path, *args):
                if path.startswith("commits/"):
                    return dict(sha="tested")
                if path.startswith("releases?"):
                    return [[]]
                if path == "releases":
                    self.assertIn("draft=true", args)
                    return dict(id=17)
                self.assertEqual(path, "releases/17")
                if "PATCH" in args:
                    self.assertIn("draft=false", args)
                    published.append(path)
                    return dict(html_url="release")
                if corrupt:
                    assets[0]["digest"] = "mismatch"
                return dict(draft=True, tag_name=self.tag, assets=assets)

            with patch.object(self.release, "api", api), patch.object(self.release, "upload", upload):
                if corrupt:
                    with self.assertRaises(SystemExit):
                        self.release.publish(self.dist, "42")
                else:
                    self.release.publish(self.dist, "42")
            self.assertEqual(len(assets), 7)
            self.assertEqual(published, [] if corrupt else ["releases/17"])


if __name__ == "__main__":
    unittest.main()
