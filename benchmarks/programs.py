"""Compare two rimalloc builds on real programs and on a web server at several thread counts."""
import json
import os
from pathlib import Path
import random
import shutil
import statistics
import subprocess

import webserver
from common import write_json

HERE = Path(__file__).resolve().parent
CACHE = HERE.parent / "target/bench-programs"
LABELS = ("baseline", "again", "candidate")
SERVER_THREADS = (1, 8, 16)
METRICS = ("cycles", "instructions", "cpu_ms", "peak_mb", "faults")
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
        (inputs / name).write_text(json.dumps(rows))
    (inputs / "input.cpp").write_text(CPLUSPLUS)
    return inputs


def launcher() -> Path:
    """Build `measure.c`."""
    CACHE.mkdir(parents=True, exist_ok=True)
    subprocess.run([os.environ.get("CC", "cc"), "-O2", str(HERE / "measure.c"), "-o", str(CACHE / "measure")], check=True)
    return CACHE / "measure"


def measured(measure: Path, library: str, command: list[str], environment: dict[str, str], **options):
    """Run a command to completion; returns its resource use and the finished process."""
    output = CACHE / "measure.txt"
    output.unlink(missing_ok=True)
    process = subprocess.run([str(measure), str(output), library, *command], env=environment, **options)
    if process.returncode:
        raise ValueError(f"measure exited {process.returncode} for {command[0]}")
    cycles, instructions, user, system, peak, minor, major, status = map(int, output.read_text().split())
    if status:
        raise ValueError(f"{command[0]} failed with status {status} and {library}")
    return {"cycles": cycles, "instructions": instructions, "cpu_ms": (user + system) / 1e3,
            "peak_mb": peak / 1024, "faults": minor + major}, process


def compare(rounds: dict[str, list[float]]) -> dict:
    """The candidate against the baseline, and how much two runs of the baseline differ.

    A change counts only if it is larger than the baseline's difference from itself in all
    but one round, and all but one round agree on its direction."""
    baseline = [(a + b) / 2 for a, b in zip(rounds["baseline"], rounds["again"])]
    if not all(baseline):
        return {}
    ratios = [c / b for c, b in zip(rounds["candidate"], baseline)]
    itself = sorted(abs(b / a - 1) for a, b in zip(rounds["baseline"], rounds["again"]))
    noise = itself[-2] if len(itself) > 3 else itself[-1]
    change = statistics.median(ratios) - 1
    allowed = 1 if len(ratios) > 3 else 0
    agree = min(sum(r <= 1 for r in ratios), sum(r >= 1 for r in ratios)) <= allowed
    return {"baseline": statistics.median(baseline), "candidate": statistics.median(rounds["candidate"]),
            "change": change, "noise": noise, "real": agree and abs(change) > max(noise, .003)}


def server_cpus(allowed: list[int]) -> tuple[list[int], list[int]]:
    """The machine's CPUs in two halves that share no core, hyperthreads last."""
    cores: dict[tuple[str, str], list[int]] = {}
    for cpu in allowed:
        topology = Path(f"/sys/devices/system/cpu/cpu{cpu}/topology")
        cores.setdefault(((topology / "physical_package_id").read_text(), (topology / "core_id").read_text()), []).append(cpu)
    threads = list(cores.values())
    half = len(threads) // 2

    def order(group):
        return [cpus[level] for level in range(max(map(len, group), default=0)) for cpus in group if level < len(cpus)]
    return order(threads[:half]), order(threads[half:])


def show(rows: list[dict], metrics: tuple[str, ...], width: int = 24) -> None:
    print(f"\n{'':18}" + "".join(f"{metric:>{width}}" for metric in metrics))
    for row in rows:
        cells = []
        for metric in metrics:
            result = row["metrics"].get(metric)
            if not result:
                cells.append("-")
            elif metric in ("cycles", "instructions"):
                cells.append(f"{result['change'] * 100:+.1f}%" + (" *" if result["real"] else "  "))
            else:
                digits = 0 if metric == "faults" else 1
                cells.append(f"{result['baseline']:.{digits}f} -> {result['candidate']:.{digits}f}" + (" *" if result["real"] else "  "))
        print(f"{row['name']:18}" + "".join(f"{cell:>{width}}" for cell in cells), flush=True)


def add_arguments(parser, positive, default_jobs):
    parser.add_argument("--baseline", default="HEAD", help="git revision (built and cached) or path to a .so")
    parser.add_argument("--candidate", help=".so to test (default: build the working tree)")
    parser.add_argument("--env", action="append", default=[], metavar="NAME=VALUE",
                        help="set for the candidate only, to try an option; repeat for more")
    parser.add_argument("--only", action="append", help="programs whose name contains this, or 'server'; repeat for more")
    parser.add_argument("--rounds", type=lambda v: positive(v, 3), default=9, help="runs of each program per build")
    parser.add_argument("--server-rounds", type=lambda v: positive(v, 3), default=3)
    parser.add_argument("--server-secs", type=positive, default=2)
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
        rows.append({"name": name, "runs": runs, "metrics": {
            metric: compare({label: [run[metric] for run in runs[label]] for label in LABELS}) for metric in METRICS}})
    if missing:
        print(f"not installed, skipped: {', '.join(sorted(set(missing)))}")
    return rows


def run_server(args, libraries, extra, generator, driver, core) -> list[dict]:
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
                          "warmup_secs": 0, "duration_secs": args.server_secs, "sample_secs": .1,
                          "environment": extra if label == "candidate" else {}}
                result = webserver.measure(config, directory / f"{threads}-{round_index}-{label}")["run"]
                runs[label].append({"thousand_per_s": result["requests_per_second"] / 1e3,
                                    "cpu_us_each": result["cpu_seconds_per_request"] * 1e6,
                                    "peak_mb": result["peak_server_pss_bytes"] / 2**20})
        rows.append({"name": f"server, {threads} thread{'s' if threads > 1 else ''}", "runs": runs, "metrics": {
            metric: compare({label: [run[metric] for run in runs[label]] for label in LABELS})
            for metric in runs["baseline"][0]}})
    return rows


def run(args, driver) -> int:
    extra = dict(setting.split("=", 1) for setting in args.env)
    core = driver.build(args.jobs, harness=False)
    baseline = Path(args.baseline).resolve() if Path(args.baseline).is_file() else driver.baseline_library(args.baseline, args.jobs)
    candidate = Path(args.candidate).resolve(strict=True) if args.candidate else Path(core["rust_library"])
    libraries = {"baseline": baseline, "again": baseline, "candidate": candidate}
    print(f"baseline  {baseline}\ncandidate {candidate}" + "".join(f"\n          {setting}" for setting in args.env), flush=True)
    generator = random.Random(1)
    programs = run_programs(args, libraries, extra, generator)
    if programs:
        show(programs, METRICS)
    servers = []
    if not args.only or any("server".startswith(part) or part.startswith("server") for part in args.only):
        servers = run_server(args, libraries, extra, generator, driver, core)
        show(servers, ("thousand_per_s", "cpu_us_each", "peak_mb"))
    if not programs and not servers:
        raise driver.BenchError(f"no program matches {args.only}")
    print("\n* larger than the difference between two sets of runs of the baseline; the rest is noise")
    write_json(CACHE / "last.json", {"baseline": str(baseline), "candidate": str(candidate), "candidate_env": extra,
                                     "rows": programs + servers})
    print(f"Every run: {CACHE / 'last.json'}")
    return 0
