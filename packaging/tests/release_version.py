"""Run with python3 packaging/tests/release_version.py."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / 'release-version.py'


class ReleaseVersionTest(unittest.TestCase):
    def test_only_tag_equal_to_workspace_version_is_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = Path(tmp) / 'Cargo.toml'
            manifest.write_text('[workspace.package]\nversion = "0.1.0"\n', encoding='utf-8')
            for tag, ok in [('v0.1.0', True), ('v0.1.1', False), ('0.1.0', False), ('v', False)]:
                with self.subTest(tag=tag):
                    run = subprocess.run([sys.executable, str(SCRIPT), str(manifest), tag], capture_output=True)
                    self.assertEqual(run.returncode == 0, ok, run.stderr)


if __name__ == '__main__':
    unittest.main()
