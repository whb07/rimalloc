import Rimalloc.Trace
import Rimalloc.CommitTrace
import Rimalloc.LifecycleTrace

/-!
# `lake exe replay`

`lake exe replay [--check-normalize] TRACE...` replays each trace through the
L2 model (`Rimalloc.Trace`). `lake exe replay --self-test` replays built-in
traces: one the model must accept and several broken ones it must reject.
-/

namespace Rimalloc.Trace

/-- A trace that exercises allocation, local and remote frees, collection,
abandonment through the bitmap, claiming, reclaiming and release. -/
def good : List String := [
  "rimalloc-trace 1",
  "1 0 init 0x1000 0 0 1 64 0 4",
  "2 0 extend 0x1000 2 2",
  "3 0 alloc 0x1000 0 1",
  "4 0 alloc 0x1000 1 2",
  "5 0 free 0x1000 0 1",
  "6 0 alloc 0x1000 0 2",
  "7 1 push 0x1000 1 0",
  "8 0 collect 0x1000 1 1",
  "9 0 abandon 0x1000",
  "10 0 map 0x1000",
  "11 0 unown 0x1000",
  "12 1 find 0x1000",
  "13 1 claim 0x1000 1",
  "14 1 reclaim 0x1000",
  "15 1 free 0x1000 0 0",
  "16 1 release 0x1000",
  "17 1 init 0x1000 0 0 1 64 0 4",
  "18 1 extend 0x1000 1 1",
  "19 1 alloc 0x1000 0 1"]

/-- Broken traces, each with the reason it must be rejected. -/
def bad : List (String × List String) := [
  ("a block handed out twice", [
    "1 0 init 0x1000 0 0 1 64 0 4", "2 0 extend 0x1000 2 2",
    "3 0 alloc 0x1000 0 1", "4 0 alloc 0x1000 0 2"]),
  ("a local free by a thread that does not own the page", [
    "1 0 init 0x1000 0 0 1 64 0 4", "2 0 extend 0x1000 1 1",
    "3 0 alloc 0x1000 0 1", "4 1 free 0x1000 0 0"]),
  ("unown that would strand the page (every allocated block is on tf)", [
    "1 0 init 0x1000 0 0 1 64 0 4", "2 0 extend 0x1000 1 1",
    "3 0 alloc 0x1000 0 1", "4 0 abandon 0x1000", "5 0 map 0x1000",
    "6 1 push 0x1000 0 0", "7 0 unown 0x1000"]),
  ("a used count that disagrees with the model", [
    "1 0 init 0x1000 0 0 1 64 0 4", "2 0 extend 0x1000 1 1",
    "3 0 alloc 0x1000 0 2"]),
  ("claiming a page whose bit was never found", [
    "1 0 init 0x1000 0 0 1 64 0 4", "2 0 abandon 0x1000", "3 1 claim 0x1000 0"])]

def run (lines : Array String) (checkNormalize : Bool) : Except String Nat := do
  let evs ← parse lines
  let n ← replay evs checkNormalize
  let m ← (Rimalloc.CommitTrace.replay evs).mapError (s!"commit model: " ++ ·)
  let k ← (Rimalloc.LifecycleTrace.replay evs).mapError (s!"queue model: " ++ ·)
  return n + m + k

/-- Commit-model traces: one the model must accept, and broken ones. -/
def goodCommit : List String := [
  "1 0 carena 0x9000 6 1 1 0 1 1 1",
  "2 0 cclaim 0x9000 1 2 1",
  "3 0 csetup 0x9000 1 1 1",
  "4 0 crelease 0x9000 1 0",
  "5 0 csched 0x9000 1 2 2",
  "6 0 cfree 0x9000 1 2",
  "7 1 cpclaim 0x9000 1 2",
  "8 1 crun 0x9000 1 2 2 1",
  "9 1 cpfree 0x9000 1 2",
  "10 0 cclaim 0x9000 1 3 0",
  "11 0 crun 0x9000 3 1 1 1",
  "12 0 csetup 0x9000 1 0 0",
  "13 0 cextend 0x9000 1 2",
  "14 0 crelease 0x9000 1 2",
  "15 0 csched 0x9000 1 3 0",
  "16 0 cfree 0x9000 1 3"]

def badCommit : List (String × List String) := [
  ("Rust reports zeroed memory that was dirtied", [
    "1 0 carena 0x9000 6 1 1 0 1 1 1", "2 0 cclaim 0x9000 1 1 1", "3 0 csetup 0x9000 1 1 1",
    "4 0 crelease 0x9000 1 0", "5 0 csched 0x9000 1 1 0", "6 0 cfree 0x9000 1 1",
    "7 0 cclaim 0x9000 1 1 1", "8 0 csetup 0x9000 1 1 1"]),
  ("a page that commits on demand releases without reconciling its commits", [
    "1 0 carena 0x9000 6 1 1 0 1 0 1", "2 0 cclaim 0x9000 1 2 0", "3 0 csetup 0x9000 1 0 0",
    "4 0 cextend 0x9000 1 1", "5 0 crelease 0x9000 1 0"]),
  ("a purge claims a range a page holds", [
    "1 0 carena 0x9000 6 1 1 0 1 1 1", "2 0 cclaim 0x9000 1 2 1", "3 0 csetup 0x9000 1 1 1",
    "4 0 crelease 0x9000 1 0", "5 0 csched 0x9000 1 2 2", "6 0 cfree 0x9000 1 2",
    "7 0 cclaim 0x9000 1 2 1", "8 0 csetup 0x9000 1 1 0", "9 1 cpclaim 0x9000 1 2"])]

/-- Page-queue traces (`l…` events): one the model must accept, and broken
ones. Heap 0x5000; queue 1 is a small size class, 74 the full queue. -/
def goodQueues : List String := [
  "1 0 lpush 0x5000 0xA000 0 0 1 0", "2 0 lobs 0x5000 1 1 0xA000 0xA000 1",
  "3 0 lpush 0x5000 0xB000 0 0 1 1", "4 0 lobs 0x5000 1 2 0xA000 0xA000 2",
  "5 0 lselect 0x5000 0xB000 0 0", "6 0 lobs 0x5000 1 2 0xB000 0xB000 2",
  "7 0 ltofull 0x5000 0xB000 1 0", "8 0 lobs 0x5000 1 1 0xA000 0xA000 2",
  "9 0 lobs 0x5000 74 1 0xB000 0 2",
  "10 0 lunfull 0x5000 0xB000 0 0", "11 0 lobs 0x5000 74 0 0 0 2",
  "12 0 lobs 0x5000 1 2 0xA000 0xA000 2",
  "13 0 lremove 0x5000 0xA000 0 0", "14 0 lobs 0x5000 1 1 0xB000 0xB000 1",
  "15 0 lretire 0x5000 0xB000 0 16", "16 0 lretire 0x5000 0xB000 0 15",
  "17 0 lretire 0x5000 0xB000 0 0", "18 0 lremove 0x5000 0xB000 0 0",
  "19 0 lobs 0x5000 1 0 0 0 0", "20 0 lteardown 0x5000"]

def badQueues : List (String × List String) := [
  ("the in-full flag stays set after unfull", [
    "1 0 lpush 0x5000 0xA000 0 0 1 0", "2 0 ltofull 0x5000 0xA000 1 0",
    "3 0 lunfull 0x5000 0xA000 1 0"]),
  ("a page that joins an empty queue is not in the direct cache", [
    "1 0 lpush 0x5000 0xA000 0 0 1 1", "2 0 lobs 0x5000 1 1 0xA000 0 1"]),
  ("a queue count that disagrees with the model", [
    "1 0 lpush 0x5000 0xA000 0 0 1 0", "2 0 lobs 0x5000 1 2 0xA000 0xA000 1"]),
  ("selecting a page the heap does not own", ["1 0 lselect 0x5000 0xA000 0 0"]),
  ("retiring a page that shares its queue", [
    "1 0 lpush 0x5000 0xA000 0 0 1 0", "2 0 lpush 0x5000 0xB000 0 0 1 0",
    "3 0 lretire 0x5000 0xA000 0 16"])]

def selfTest : IO UInt32 := do
  let mut failed := false
  match run good.toArray true with
  | .ok n => IO.println s!"  [ok] the good trace replays ({n} model actions)"
  | .error msg =>
    failed := true
    IO.println s!"  [FAIL] the good trace is rejected:\n{msg}"
  match run goodCommit.toArray false with
  | .ok n => IO.println s!"  [ok] the good commit trace replays ({n} model steps)"
  | .error msg =>
    failed := true
    IO.println s!"  [FAIL] the good commit trace is rejected:\n{msg}"
  match run goodQueues.toArray false with
  | .ok n => IO.println s!"  [ok] the good page-queue trace replays ({n} model steps)"
  | .error msg =>
    failed := true
    IO.println s!"  [FAIL] the good page-queue trace is rejected:\n{msg}"
  for (why, lines) in bad ++ badCommit ++ badQueues do
    match run lines.toArray true with
    | .ok _ =>
      failed := true
      IO.println s!"  [MISSED] {why}"
    | .error msg =>
      let first := (msg.splitOn "\n").getD 1 msg
      IO.println s!"  [caught] {why}:{first}"
  return if failed then 1 else 0

def main (args : List String) : IO UInt32 := do
  if args == ["--self-test"] then return ← selfTest
  let checkNormalize := args.contains "--check-normalize"
  let files := args.filter (· != "--check-normalize")
  if files.isEmpty then
    IO.eprintln "usage: replay [--check-normalize] TRACE... | replay --self-test"
    return 2
  let mut failed := false
  for f in files do
    let lines ← IO.FS.lines f
    match run lines checkNormalize with
    | .ok n => IO.println s!"ok: {f}: {lines.size} lines, {n} model actions"
    | .error msg =>
      failed := true
      IO.println s!"REJECTED: {f}\n  {msg}"
  return if failed then 1 else 0

end Rimalloc.Trace

def main (args : List String) : IO UInt32 := Rimalloc.Trace.main args
