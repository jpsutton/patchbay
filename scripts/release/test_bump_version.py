"""python3 -m unittest scripts/release/test_bump_version.py"""
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import bump_version as bv  # noqa: E402


class BumpVersion(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for file in bv.FILES:
            (self.root / file).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(bv.ROOT / file, self.root / file)

    def test_file_list_covers_every_manifest_and_lockfile(self):
        tracked = bv.tracked_manifests(bv.ROOT)
        self.assertEqual(sorted(tracked), sorted(f for f in bv.FILES if "Cargo." in f))

    def test_vendored_manifests_are_never_bump_targets(self):
        tracked = subprocess.run(
            ["git", "ls-files", "*Cargo.toml", "*Cargo.lock"],
            cwd=bv.ROOT, check=True, capture_output=True, text=True,
        ).stdout.split()
        vendored = [f for f in tracked if f.startswith("vendor/")]
        self.assertTrue(vendored, "no vendored manifest is tracked: the exclusion is untested")
        for f in vendored:
            self.assertNotIn(f, bv.FILES)
            self.assertNotIn(f, bv.tracked_manifests(bv.ROOT))

    def test_a_vendored_crate_in_the_lockfile_is_not_a_bump_target(self):
        text = (bv.ROOT / "src-tauri/Cargo.lock").read_text()
        self.assertIn('name = "tao"\nversion = "0.37.1"', text)
        self.assertNotIn("0.37.1", bv.versions("src-tauri/Cargo.lock", text))

    def test_rewrite_changes_only_the_version_lines(self):
        old = bv.current(self.root)
        own_packages = sum(len(got) for got in bv.found(self.root).values())
        bv.rewrite(self.root, "99.98.97")
        self.assertEqual(bv.current(self.root), "99.98.97")
        changed = 0
        for file in bv.FILES:
            before = (bv.ROOT / file).read_text().splitlines()
            after = (self.root / file).read_text().splitlines()
            self.assertEqual(len(before), len(after), file)
            for a, b in zip(before, after):
                if a != b:
                    changed += 1
                    self.assertEqual(a.replace(old, "99.98.97"), b, file)
        self.assertEqual(changed, own_packages)

    def test_disagreement_is_reported(self):
        path = self.root / bv.PKGBUILD
        path.write_text(bv.PKGBUILD_RE.sub("pkgver=0.0.1", path.read_text()))
        with self.assertRaises(SystemExit) as raised:
            bv.current(self.root)
        self.assertIn("PKGBUILD=0.0.1", str(raised.exception))

    def test_a_version_that_is_not_x_y_z_is_refused(self):
        bv.rewrite(self.root, "1.0.0$(id)")
        with self.assertRaises(SystemExit):
            bv.current(self.root)

    def test_bump_refuses_a_bad_version(self):
        with self.assertRaises(SystemExit):
            bv.bump(self.root, "1.2")


if __name__ == "__main__":
    unittest.main()
