"""Compare two rimalloc builds on real programs and on a web server at several thread counts."""
import argparse
import bisect
from collections import Counter
import contextlib
import functools
import itertools
import json
import os
from pathlib import Path
import random
import re
import shutil
import statistics
import subprocess
import tempfile

import nginx
import webserver
from common import build_c, replacing, table, write_json

HERE = Path(__file__).resolve().parent
CACHE = HERE.parent / "target/bench-programs"
LABELS = ("baseline", "again", "candidate")
SERVER_THREADS = (1, 8, 16)
MISSES = {"cache_misses", "tlb_misses"}
MIN_ROUNDS = 7  # with fewer, no difference is large enough to be more than chance
# A commit that every clone has, so that git always prints the same history.
GIT_COMMIT = "b6488aad"
PERL = 'my %h; for my $i (1..120000) { $h{"key$i"}=[$i,"v$i"]; } my $s=0; $s+=$h{$_}[0] for keys %h; print "$s\\n";'
SQL = ("create table t(a,b); with recursive c(x) as (select 1 union all select x+1 from c where x<200000) "
       "insert into t select x,hex(x) from c; select count(distinct b) from t;")
CPLUSPLUS = """#include <iostream>
#include <map>
#include <string>
#include <vector>
int main() {
  std::map<std::string, std::vector<int>> m;
  for (int i = 0; i < 9; i++) m[std::to_string(i)].push_back(i);
  std::cout << m.size();
}
"""


def workloads(inputs: Path) -> dict[str, tuple[list[str], dict[str, str]]]:
    """Each program's command and environment."""
    malloc = {"PYTHONMALLOC": "malloc"}
    parse = "import json,sys; print(len(json.dumps(json.load(open(sys.argv[1])))))"
    return {
        "python start": (["python3", "-c", "pass"], malloc),
        "python json": (["python3", "-c", parse, str(inputs / "large.json")], malloc),
        "jq small": (["jq", "-c", "map(.id)|add", str(inputs / "small.json")], {}),
        "jq large": (["jq", "-c", "map(.score)|add", str(inputs / "large.json")], {}),
        "git log --stat": (["git", "-C", str(HERE.parent), "log", "--stat", "-n", "300", GIT_COMMIT], {}),
        "perl hash": (["perl", "-e", PERL], {}),
        "ruby strings": (["ruby", "-e", 'a=(1..200000).map{|i|"s#{i}"};puts a.size'], {}),
        "sqlite": (["sqlite3", ":memory:", SQL], {}),
        "clang++ -O1": (["clang++", "-O1", "-c", str(inputs / "input.cpp"), "-o", "/dev/null"], {}),
    }


def prepare_inputs() -> Path:
    """Write the programs' input files, the same on every machine."""
    inputs = CACHE / "inputs"
    inputs.mkdir(parents=True, exist_ok=True)
    generator = random.Random(1)
    for name, count in (("large.json", 60_000), ("small.json", 400)):
        rows = [{"id": i, "name": f"user-{generator.randrange(10**9)}", "score": generator.random(),
                 "tags": [f"tag{generator.randrange(500)}" for _ in range(4)],
                 "address": {"street": f"{generator.randrange(999)} Main", "zip": generator.randrange(99999)}}
                for i in range(count)]
        with replacing(inputs / name) as file:
            file.write_text(json.dumps(rows))
    with replacing(inputs / "input.cpp") as file:
        file.write_text(CPLUSPLUS)
    return inputs


def launcher() -> Path:
    """Build `measure.c`."""
    return build_c(HERE / "measure.c", CACHE / "measure")


def measured(measure: Path, library: str, command: list[str], environment: dict[str, str], **options):
    """Run a command to completion; returns its resource use and the finished process."""
    with tempfile.NamedTemporaryFile("r") as output:
        process = subprocess.run([str(measure), output.name, library, *command], env=environment, **options)
        if process.returncode:
            raise ValueError(f"measure exited {process.returncode} for {command[0]}")
        cycles, instructions, cache, tlb, user, system, peak, minor, major, status = map(int, output.read().split())
    if status:
        raise ValueError(f"{command[0]} failed with status {status} and {library}")
    return {"cycles": cycles, "instructions": instructions, "cache_misses": cache, "tlb_misses": tlb,
            "cpu_ms": (user + system) / 1e3, "peak_mb": peak / 1024, "faults": minor + major}, process


@contextlib.contextmanager
def counted(measure: Path, counts: dict, pid: int):
    """Count the misses of a running process while the block runs."""
    with subprocess.Popen([str(measure), "-p", str(pid)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as process:
        process.stdout.readline()  # it counts from here on
        yield
        output, _ = process.communicate()
    if process.returncode:
        raise ValueError(f"measure exited {process.returncode} for process {pid}")
    _, _, counts["cache_misses"], counts["tlb_misses"] = map(int, output.split())


def check_settings(library: Path, settings: dict[str, str]) -> None:
    """Reject options that the library does not know, or values it does not accept: it would
    ignore them, and the comparison would then wrongly show that they make no difference."""
    options = {name for name in settings if name.startswith("RIMALLOC_")}
    if not options:
        return
    printed = subprocess.run([shutil.which("true")], stderr=subprocess.PIPE, text=True, check=True, env={
        **os.environ, **settings, "RIMALLOC_VERBOSE": "1", "LD_PRELOAD": str(library)}).stderr
    known = {f"RIMALLOC_{name.upper()}" for name in re.findall(r"^option '(\w+)'", printed, re.MULTILINE)}
    if unknown := sorted(options - known):
        raise ValueError(f"{library} has no option {', '.join(unknown)}; it has {', '.join(sorted(known)) or 'none'}")
    if rejected := re.findall(r"environment option (\w+) has an invalid value", printed):
        raise ValueError(f"invalid value for {', '.join(name.upper() for name in rejected)}")


def chance(rounds: dict[str, list[float]]) -> float:
    """How often dealing the labels at random within each round would set the candidate apart from
    the baseline at least this much, in either direction.

    An exact aligned rank test: each round is leveled by its mean, so that a machine that gets
    slower does not matter, and ranks keep an outlier from looking like a difference. It can
    hide one, which more rounds overcome."""
    leveled = [[value / sum(values) for value in values] for values in zip(*(rounds[label] for label in ("candidate", "baseline", "again")))]
    order = sorted(itertools.chain(*leveled))
    ranks = [[bisect.bisect_left(order, value) + bisect.bisect_right(order, value) for value in values] for values in leveled]
    ways = Counter({0: 1})  # for each possible rank sum, how many ways of dealing give it
    for choices in ranks:
        ways = sum((Counter({total + rank: count for total, count in ways.items()}) for rank in choices), Counter())
    # Three times the distance from the middle, to stay with whole numbers.
    middle, candidate = sum(map(sum, ranks)), sum(choices[0] for choices in ranks)
    return sum(count for total, count in ways.items() if abs(3 * total - middle) >= abs(3 * candidate - middle)) / ways.total()


def compare(rounds: dict[str, list[float]]) -> dict:
    """The candidate against the two runs of the baseline. A run shows some 70 numbers, so the
    limit for a real difference is low enough that chance rarely marks any of them."""
    if not all(itertools.chain(*rounds.values())):
        return {}  # some runs could not be counted
    baseline = [(a + b) / 2 for a, b in zip(rounds["baseline"], rounds["again"])]
    change = statistics.median(c / b for c, b in zip(rounds["candidate"], baseline)) - 1
    luck = chance(rounds)
    return {"baseline": statistics.median(baseline), "candidate": statistics.median(rounds["candidate"]),
            "change": change, "chance": luck, "real": luck <= .001 and abs(change) > .003}


def verdicts(name: str, runs: dict[str, list[dict]]) -> dict:
    """All runs of one program, and what they say about each metric."""
    return {"name": name, "runs": runs, "metrics": {
        metric: compare({label: [run[metric] for run in runs[label]] for label in LABELS})
        for metric in runs["baseline"][0]}}


def server_cpus(allowed: list[int]) -> tuple[list[int], list[int]]:
    """The machine's CPUs in two halves that share no core, hyperthreads last."""
    cores = nginx.physical_cores(allowed)
    half = len(cores) // 2

    def order(group):
        return [cpus[level] for level in range(max(map(len, group), default=0)) for cpus in group if level < len(cpus)]
    return order(cores[:half]), order(cores[half:])


def cell(metric: str, results: dict[str, dict]) -> str:
    """What the comparison says about one metric of a program."""
    result = results[metric]
    if not result or metric in MISSES and not results["instructions"]:
        return "-  "
    # Misses as a share, or a program with hardly any would seem to change a lot. Of the same instructions
    # for both, so that a candidate that needs fewer of them does not seem to miss more.
    scale = 1000 / results["instructions"]["baseline"] if metric in MISSES else 1
    digits = 0 if metric == "faults" else 2 if "misses" in metric else 1
    text = (f"{result['change'] * 100:+.1f}%" if metric in ("cycles", "instructions")
            else f"{result['baseline'] * scale:.{digits}f} -> {result['candidate'] * scale:.{digits}f}")
    return text + (" *" if result["real"] else "  ")


def show(rows: list[dict]) -> None:
    if not rows:
        return
    names = [metric + ("/1000" if metric in MISSES else "") + "  " for metric in rows[0]["metrics"]]
    table("Baseline -> candidate", ["", *names], [[row["name"], *(cell(metric, row["metrics"]) for metric in row["metrics"])] for row in rows],
          "/1000: for every 1000 instructions of the baseline. Whether that matters, the cycles tell." if MISSES & {*rows[0]["metrics"]} else "")
    if any(not result for row in rows for result in row["metrics"].values()):
        print("  -: not counted. The processor's counters are not allowed (perf_event_paranoid), missing (virtual machines) or in use.")


def setting(text: str) -> str:
    if "=" not in text:
        raise argparse.ArgumentTypeError("must be NAME=VALUE")
    return text


def add_arguments(parser, positive, default_jobs):
    parser.add_argument("--env", action="append", type=setting, default=[], metavar="NAME=VALUE",
                        help="set for the candidate only, to try an option; repeat for more")
    parser.add_argument("--only", action="append", help="programs whose name contains this, or 'server'; repeat for more")
    parser.add_argument("--rounds", type=lambda v: positive(v, MIN_ROUNDS), default=9, help="runs of each program per build")
    parser.add_argument("--server-rounds", type=lambda v: positive(v, MIN_ROUNDS), default=MIN_ROUNDS)
    parser.add_argument("--server-secs", type=positive, default=1)
    parser.add_argument("--jobs", type=positive, default=default_jobs)


def run_programs(args, libraries, extra, generator) -> list[dict]:
    measure, rows, missing = launcher(), [], []
    names = {name: value for name, value in workloads(prepare_inputs()).items()
             if not args.only or any(part in name for part in args.only)}
    for name, (command, settings) in names.items():
        if shutil.which(command[0]) is None:
            missing.append(command[0])
            continue
        runs = {label: [] for label in LABELS}
        # The first run only warms up the page cache.
        order = [label for _ in range(args.rounds) for label in generator.sample(LABELS, len(LABELS))]
        for index, label in enumerate(["baseline", *order]):
            environment = {**os.environ, **settings, **(extra if label == "candidate" else {})}
            environment.pop("LD_PRELOAD", None)
            usage, _ = measured(measure, str(libraries[label]), command, environment,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            if index:
                runs[label].append(usage)
        rows.append(verdicts(name, runs))
    if missing:
        print(f"not installed, skipped: {', '.join(sorted(set(missing)))}")
    return rows


def run_server(args, libraries, extra, generator, driver, core) -> list[dict]:
    measure = launcher()
    server, load = server_cpus(sorted(os.sched_getaffinity(0)))
    artifacts = webserver.build(core, args.jobs, driver)
    runtime = {"binaries": artifacts["binaries"], "wrk": artifacts["wrk"],
               "libraries": {label: str(path) for label, path in libraries.items()}}
    rows, directory = [], CACHE / "server"
    shutil.rmtree(directory, ignore_errors=True)
    for threads in SERVER_THREADS:
        if threads > len(server):
            print(f"server with {threads} threads skipped: half of this machine is {len(server)} CPUs")
            continue
        runs = {label: [] for label in LABELS}
        for round_index in range(args.server_rounds):
            for label in generator.sample(LABELS, len(LABELS)):
                config = {"artifacts": runtime, "scenario": "json", "allocator": label, "server_cpus": server[:threads],
                          "load_cpus": load, "load_threads": len(load), "connections": max(64, 16 * threads),
                          "warmup_secs": 0, "duration_secs": args.server_secs,
                          "environment": extra if label == "candidate" else {}}
                counts = {}
                result = webserver.measure(config, directory / f"{threads}-{round_index}-{label}",
                                           functools.partial(counted, measure, counts))["run"]
                runs[label].append({"thousand_per_s": result["requests_per_second"] / 1e3,
                                    "cpu_us_each": result["cpu_seconds_per_request"] * 1e6,
                                    **{f"{name}_each": count / result["requests"] for name, count in counts.items()},
                                    "peak_mb": result["peak_server_pss_bytes"] / 2**20})
        rows.append(verdicts(f"server, {threads} thread{'s' if threads > 1 else ''}", runs))
    return rows


def run(args, driver) -> int:
    extra = dict(text.split("=", 1) for text in args.env)
    core = driver.build(args.jobs, harness=False)
    baseline, candidate = driver.compared_libraries(args, core)
    check_settings(candidate, extra)
    libraries = {"baseline": baseline, "again": baseline, "candidate": candidate}
    print(f"baseline  {baseline}\ncandidate {candidate}" + "".join(f"\n          {text}" for text in args.env), flush=True)
    generator = random.Random(1)
    programs = run_programs(args, libraries, extra, generator)
    show(programs)
    servers = []
    if not args.only or any(part in "server" for part in args.only):
        servers = run_server(args, libraries, extra, generator, driver, core)
        show(servers)
    if not programs and not servers:
        raise driver.BenchError(f"no program matches {args.only}")
    print("\n* a real difference: chance alone would show one this clear less than once in 1000 numbers")
    write_json(CACHE / "last.json", {"baseline": str(baseline), "candidate": str(candidate), "candidate_env": extra,
                                     "rows": programs + servers})
    print(f"Every run: {CACHE / 'last.json'}")
    return 0
