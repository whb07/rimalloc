"""The program comparison must report real changes, and only those."""
import os
from pathlib import Path
import sys
import unittest

import bench
import programs


class Verdicts(unittest.TestCase):
    def rounds(self, baseline, again, candidate):
        return programs.compare({"baseline": baseline, "again": again, "candidate": candidate})

    def test_a_change_must_exceed_the_baselines_difference_from_itself(self):
        steady, similar = [100] * 6, [100.2, 99.9, 100.1, 100, 99.8, 100.1]
        self.assertTrue(self.rounds(steady, similar, [97] * 6)["real"])
        self.assertFalse(self.rounds(steady, similar, [100.1] * 6)["real"])
        noisy = [104, 96, 103, 105, 95, 97]
        self.assertFalse(self.rounds(steady, noisy, [97] * 6)["real"])

    def test_rounds_must_agree_but_one_may_be_an_outlier(self):
        steady = [100] * 6
        self.assertTrue(self.rounds(steady, steady, [97, 97, 97, 97, 97, 130])["real"])
        self.assertTrue(self.rounds(steady, [100, 100, 100, 100, 100, 130], [97] * 6)["real"])
        self.assertFalse(self.rounds(steady, steady, [97, 97, 97, 97, 103, 103])["real"])
        self.assertFalse(self.rounds([100] * 3, [100] * 3, [97, 97, 103])["real"])

    def test_missing_counts_have_no_verdict(self):
        self.assertEqual(self.rounds([0] * 3, [0] * 3, [0] * 3), {})
        self.assertIsNone(bench.median_ratio({"baseline": [0, 0], "candidate": [0, 0]}))
        self.assertEqual(bench.median_ratio({"baseline": [1, 2, 4], "candidate": [2, 2, 2]}), 1)


@unittest.skipUnless(sys.platform == "linux", "uses perf_event_open and LD_PRELOAD")
class Launcher(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.measure = programs.launcher()

    def usage(self, *command, library="-", **environment):
        return programs.measured(self.measure, library, list(command), {**os.environ, **environment})[0]

    def test_peak_memory_is_the_programs_own(self):
        ballast = bytearray(os.urandom(1 << 20)) * 200  # this process is far larger than `true`
        self.assertLess(self.usage("true")["peak_mb"], 8)
        grown = self.usage(sys.executable, "-c", "x = bytearray(b'x') * (100 << 20)")["peak_mb"]
        self.assertTrue(100 < grown < 160, grown)
        self.assertEqual(len(ballast), 200 << 20)

    def test_child_processes_are_counted(self):
        one = self.usage(sys.executable, "-c", "sum(range(3_000_000))")
        nested = self.usage("sh", "-c", f"{sys.executable} -c 'sum(range(3_000_000))'; true")
        for metric in ("cpu_ms", "instructions"):
            if one[metric]:
                self.assertGreater(nested[metric], one[metric] / 2)

    def test_failures_are_not_measurements(self):
        with self.assertRaisesRegex(ValueError, "failed with status"):
            self.usage("sh", "-c", "exit 3")
        with self.assertRaisesRegex(ValueError, "failed with status"):
            self.usage("/nonexistent/program")


class Inputs(unittest.TestCase):
    def test_inputs_are_reproducible(self):
        directory = programs.prepare_inputs()
        first = {path.name: path.read_bytes() for path in Path(directory).iterdir()}
        programs.prepare_inputs()
        self.assertEqual(first, {path.name: path.read_bytes() for path in Path(directory).iterdir()})
        self.assertEqual(set(first), {"large.json", "small.json", "input.cpp"})

    def test_cli_applies_settings_to_the_candidate_only(self):
        args = bench.parse_args(["programs", "--env", "RIMALLOC_ALLOW_THP=0", "--only", "jq"])
        self.assertEqual((args.baseline, args.candidate, args.env, args.only), ("HEAD", None, ["RIMALLOC_ALLOW_THP=0"], ["jq"]))
        with self.assertRaises(SystemExit):
            bench.parse_args(["programs", "--rounds", "2"])


if __name__ == "__main__":
    unittest.main()
