from __future__ import annotations

import hashlib
import json
import pathlib
import unittest

import windows_smoke


class SharedFixtureContractTests(unittest.TestCase):
    def test_manifest_matches_signed_clip(self) -> None:
        self.assertTrue(windows_smoke.CLIP.is_file())
        self.assertTrue(windows_smoke.MANIFEST.is_file())
        manifest = json.loads(windows_smoke.MANIFEST.read_text(encoding="utf-8"))
        clip = windows_smoke.CLIP.read_bytes()
        self.assertEqual(manifest["schema"], "nova-native-smoke/clip/1")
        self.assertEqual(manifest["sha256"], hashlib.sha256(clip).hexdigest())
        self.assertEqual(manifest["bytes"], len(clip))
        self.assertEqual((manifest["width"], manifest["height"]), (640, 360))
        self.assertEqual(manifest["duration_ms"], 10000)
        self.assertEqual(manifest["phase_ms"], 2000)
        self.assertEqual([entry["name"] for entry in manifest["palette"]],
                         ["R", "G", "B", "W"])

    def test_fixture_rejects_missing_token_and_summary_has_no_secret(self) -> None:
        if not windows_smoke.FIXTURE_DIR.is_dir():
            self.skipTest("共享夹具目录不存在")
        import jellyfin_loopback
        fixture = jellyfin_loopback.Fixture(
            windows_smoke.CLIP, password="unit-test-password")
        try:
            base_url = fixture.start()
            probe = windows_smoke.probe_fixture_auth(base_url)
            self.assertTrue(probe["rejected_unauthenticated"])
            summary = fixture.summary()
            self.assertEqual(summary["auth"]["successes"], 0)
            self.assertGreaterEqual(summary["auth"]["token_rejections"], 1)
            serialized = json.dumps(summary, ensure_ascii=False)
            self.assertNotIn(fixture.password, serialized)
            self.assertNotIn(fixture.token, serialized)
            self.assertNotIn(base_url, serialized)
        finally:
            fixture.stop()


if __name__ == "__main__":
    unittest.main()
