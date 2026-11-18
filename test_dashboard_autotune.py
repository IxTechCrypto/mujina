"""Offline tests for the dashboard proxy's auto-tune target handling.

No sockets: urlopen is patched. Run: python -m unittest test_dashboard_autotune
"""
import json
import os
import tempfile
import unittest
from unittest import mock

import dashboard


class _Resp:
    status = 200

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False


class CleanTargetTests(unittest.TestCase):
    def test_accepts_power_and_hashrate(self):
        self.assertEqual(dashboard.clean_target({"axis": "power", "value": 1300}),
                         {"axis": "power", "value": 1300.0})
        self.assertEqual(dashboard.clean_target({"axis": "hashrate", "value": 6.0}),
                         {"axis": "hashrate", "value": 6.0})

    def test_rejects_bad_input(self):
        for bad in (None, "power", {"axis": "volts", "value": 5},
                    {"axis": "power"}, {"axis": "power", "value": 0},
                    {"axis": "power", "value": -5}, {"axis": "power", "value": "15"},
                    {"axis": "power", "value": True}, {"axis": "power", "value": float("nan")},
                    {"axis": "power", "value": float("inf")}):
            self.assertIsNone(dashboard.clean_target(bad), bad)


class PatchAutotuneTests(unittest.TestCase):
    def setUp(self):
        fd, self.path = tempfile.mkstemp(suffix=".json")
        os.close(fd)
        os.remove(self.path)
        self._orig = dashboard.AUTOTUNE_PATH
        dashboard.AUTOTUNE_PATH = self.path
        self.sent = []

        def fake_urlopen(req, timeout=None):
            self.sent.append(json.loads(req.data))
            return _Resp()

        self.patcher = mock.patch.object(dashboard.urllib.request, "urlopen", fake_urlopen)
        self.patcher.start()

    def tearDown(self):
        self.patcher.stop()
        dashboard.AUTOTUNE_PATH = self._orig
        for p in (self.path, self.path + ".tmp"):
            if os.path.exists(p):
                os.remove(p)

    def test_target_wins_over_profile_and_is_sent_clean(self):
        ok, _ = dashboard.patch_autotune(
            "b0", {"enabled": True, "profile": "balanced",
                   "target": {"axis": "power", "value": 1300, "junk": 1}})
        self.assertTrue(ok)
        self.assertEqual(self.sent[-1], {"enabled": True,
                                         "target": {"axis": "power", "value": 1300.0}})

    def test_target_implies_enabled(self):
        dashboard.patch_autotune("b0", {"target": {"axis": "hashrate", "value": 6.0}})
        self.assertTrue(self.sent[-1]["enabled"])

    def test_invalid_target_is_rejected_without_a_request(self):
        ok, detail = dashboard.patch_autotune("b0", {"enabled": True,
                                                     "target": {"axis": "power", "value": -1}})
        self.assertFalse(ok)
        self.assertIn("target", detail)
        self.assertEqual(self.sent, [])

    def test_store_keeps_profile_and_target_mutually_exclusive(self):
        dashboard.patch_autotune("b0", {"enabled": True, "profile": "balanced"})
        self.assertEqual(dashboard.load_autotune_store()["b0"]["profile"], "balanced")
        dashboard.patch_autotune("b0", {"enabled": True,
                                        "target": {"axis": "power", "value": 15}})
        store = dashboard.load_autotune_store()["b0"]
        self.assertNotIn("profile", store)
        self.assertEqual(store["target"], {"axis": "power", "value": 15.0})
        dashboard.patch_autotune("b0", {"enabled": True, "profile": "quiet"})
        store = dashboard.load_autotune_store()["b0"]
        self.assertNotIn("target", store)
        self.assertEqual(store["profile"], "quiet")


class PsuProxyAndTempsTests(unittest.TestCase):
    def test_extract_board_preserves_per_chip_temperatures_and_input_w(self):
        board = {
            "name": "nerdqx-1",
            "model": "NerdQX",
            "temperatures": [
                {"name": "asic", "temperature_c": 61.1},
                {"name": "asic-0", "temperature_c": 60.1},
                {"name": "asic-1", "temperature_c": 48.6},
                {"name": "vr", "temperature_c": 44.0},
            ],
            "powers": [
                {"name": "input", "voltage_v": 12.3, "power_w": 142.0},
                {"name": "core", "voltage_v": 1.25, "power_w": 130.0},
            ],
        }
        out = dashboard._extract_board(board, [board], 7_670_000_000_000, False)
        self.assertEqual(out["input_w"], 142.0)
        self.assertEqual(len(out["temperatures"]), 4)

    def test_psu_helpers_forward_status_and_body(self):
        class _PsuResp:
            status = 200
            def read(self): return b'{"preset":"1A"}'
            def __enter__(self): return self
            def __exit__(self, *a): return False

        with mock.patch.object(dashboard.urllib.request, "urlopen", return_value=_PsuResp()):
            self.assertEqual(dashboard.fetch_psu("nerdqx-1"), (200, b'{"preset":"1A"}'))
            self.assertEqual(dashboard.patch_psu("nerdqx-1", {"fuse_rating_a": 15}), (200, b'{"preset":"1A"}'))


if __name__ == "__main__":
    unittest.main()
