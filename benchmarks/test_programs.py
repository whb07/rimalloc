"""The program comparison must report real changes, and only those."""
from concurrent.futures import ProcessPoolExecutor
import os
import random
import sys
import unittest

import bench
import heapview
import programs


class Verdicts(unittest.TestCase):
    def rounds(self, baseline, again, candidate):
        return programs.compare({"baseline": baseline, "again": again, "candidate": candidate})

    def test_clear_changes_are_real_and_noise_is_not(self):
        steady, similar = [100] * 9, [100.2, 99.9, 100.1, 100, 99.8, 100.1, 99.9, 100, 100.1]
        self.assertTrue(self.rounds(steady, similar, [97] * 9)["real"])
        self.assertTrue(self.rounds(steady, similar, [103] * 9)["real"])
        self.assertFalse(self.rounds(steady, similar, [100.1] * 9)["real"])
        noisy = [104, 96, 103, 105, 95, 97, 102, 98, 101]
        self.assertFalse(self.rounds(noisy, noisy[::-1], [98.5] * 9)["real"])

    def test_outliers_and_a_drifting_machine_do_not_decide(self):
        spread = [100 + i / 10 for i in range(15)]
        self.assertTrue(self.rounds(spread, spread[::-1], [97] * 14 + [130])["real"])
        self.assertFalse(self.rounds(spread, spread[::-1], [100.7] * 14 + [130])["real"])
        drift = [100 * 1.1**i for i in range(9)]
        again, candidate = ([value * factor for value in drift] for factor in (1.001, .97))
        self.assertTrue(self.rounds(drift, again, candidate)["real"])

    def test_chance_is_exact_and_rarely_marks_equal_builds(self):
        # Set apart in every round: one way of 3^rounds in each direction.
        self.assertAlmostEqual(programs.chance({"baseline": [2] * 7, "again": [2] * 7, "candidate": [1] * 7}), 1 / 3**7)
        self.assertEqual(programs.chance({"baseline": [1] * 7, "again": [1] * 7, "candidate": [1] * 7}), 1)
        for rounds in (programs.MIN_ROUNDS, 9):
            generator = random.Random(rounds)
            marked = sum(self.rounds(*([generator.gauss(100, 1) for _ in range(rounds)] for _ in range(3)))["real"] for _ in range(3000))
            self.assertLess(marked, 12)  # 3 expected
        self.assertGreater(1 / 3**(programs.MIN_ROUNDS - 1), .001)

    def test_missing_counts_have_no_verdict(self):
        self.assertEqual(self.rounds([0] * 3, [0] * 3, [0] * 3), {})
        self.assertIsNone(bench.median_ratio({"baseline": [0, 0], "candidate": [0, 0]}))
        self.assertEqual(bench.median_ratio({"baseline": [1, 2, 4], "candidate": [2, 2, 2]}), 1)


def failure(measure, status: int) -> str:
    try:
        return str(programs.measured(measure, "-", ["sh", "-c", f"exit {status}"], dict(os.environ)))
    except (OSError, ValueError) as error:
        return str(error)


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

    def test_measurements_at_the_same_time_do_not_mix(self):
        statuses = range(1, 100)
        with ProcessPoolExecutor(8) as pool:
            found = list(pool.map(failure, [self.measure] * len(statuses), statuses))
        self.assertEqual(found, [f"sh failed with status {status << 8} and -" for status in statuses])


class Inputs(unittest.TestCase):
    def test_inputs_are_reproducible(self):
        directory = programs.prepare_inputs()
        first = {path.name: path.read_bytes() for path in directory.iterdir()}
        programs.prepare_inputs()
        self.assertEqual(first, {path.name: path.read_bytes() for path in directory.iterdir()})
        self.assertEqual(set(first), {"large.json", "small.json", "input.cpp"})

    def test_cli_applies_settings_to_the_candidate_only(self):
        args = bench.parse_args(["programs", "--env", "RIMALLOC_ALLOW_THP=0", "--only", "jq"])
        self.assertEqual((args.baseline, args.candidate, args.env, args.only), ("HEAD", None, ["RIMALLOC_ALLOW_THP=0"], ["jq"]))
        with self.assertRaises(SystemExit):
            bench.parse_args(["programs", "--rounds", "2"])
        with self.assertRaises(SystemExit):
            bench.parse_args(["programs", "--env", "RIMALLOC_ALLOW_THP"])

    @unittest.skipUnless(sys.platform == "linux", "uses LD_PRELOAD")
    def test_settings_without_effect_are_rejected(self):
        library = heapview.build_library()
        programs.check_settings(library, {"RIMALLOC_ALLOW_THP": "0", "PYTHONMALLOC": "malloc"})
        with self.assertRaisesRegex(ValueError, "no option RIMALLOC_ALOW_THP; it has .*RIMALLOC_ALLOW_THP"):
            programs.check_settings(library, {"RIMALLOC_ALOW_THP": "0"})
        with self.assertRaisesRegex(ValueError, "invalid value for RIMALLOC_ALLOW_THP"):
            programs.check_settings(library, {"RIMALLOC_ALLOW_THP": "maybe"})


if __name__ == "__main__":
    unittest.main()
