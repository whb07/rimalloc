import Rimalloc.Trace
import Rimalloc.Model.Commit

/-!
# Replaying rimalloc's commit and purge steps through the commit model

The `c…` events of a trace (`src/allocator/model_trace.rs`) record what the
arena code does to commit state. This replays them through
`Rimalloc.Model.Commit.step`, one model instance per arena, and rejects the
run if a step's guard refuses it or if what Rust reports differs from what the
model computes. The model's theorems (`Proofs/Commit.lean`) then hold for the
run.

| op | args | model |
|---|---|---|
| `carena` | arena slices info overcommit pinned zeroed committed purgeDecommits | a fresh arena (`State.init`) |
| `cclaim` | arena st n cmt | `claim` by a fresh agent |
| `crun` | arena st n kind result | an OS operation on a run: 0 commit (`result` = reported zero), 1 setup decommit, 2 purge (`result` = 1 if it decommitted) |
| `csetup` | arena st committed zero | the claim's setup (`setupNext` per slice, `commitRest` for commits after a kept decommit), then `toPage`; Rust's `initially_committed` must match, and its `initially_zero` must be proved |
| `cextend` | arena st count | `extend` of `count` slices of the page at `st` |
| `crelease` | arena st reconciled | `release`, `reconcileNext` per slice; Rust's reconciled slices must equal the page's on-demand commits |
| `csched` | arena st n how | `scheduleNext` per slice (0 skip, 1 purge now, 2 later), using the purge runs just recorded |
| `cfree` | arena st n | `free` |
| `cpclaim` | arena st n | `drain` and `purgeClaim` by a fresh agent (recorded only when the claim succeeds) |
| `cpfree` | arena st n | `purgeNext` per slice, using the purge runs, then `purgeFree` |

Slices in events count the arena's info slices; the model starts after them.
A run event names slices, not an agent: it belongs to whoever holds them.
-/

namespace Rimalloc.CommitTrace

open Rimalloc.Model.Commit
open Rimalloc.Trace (Ev showEv)
open Rimalloc.Model (upd)

/-- One OS operation on a run, waiting for the step that uses it. -/
structure Run where
  st : Nat
  n : Nat
  kind : Nat
  result : Bool

structure Arena where
  cfg : Cfg
  info : Nat
  s : State
  /-- OS operations recorded for each agent since its last step. -/
  runs : Std.HashMap Nat (Array Run) := {}
  steps : Nat := 0

structure Replay where
  arenas : Std.HashMap Nat Arena := {}
  nextAgent : Nat := 0
  steps : Nat := 0

/-- How many steps may wrap the state's functions before it is tabulated. -/
def tabulateEvery : Nat := 64

/-- The state as array lookups over the arena's slices and the agents met so far. -/
def tabulate (c : Cfg) (agents : Nat) (s : State) : State :=
  let n := c.slices
  let owner := Array.ofFn (n := n) fun i => s.owner i.1
  let committed := Array.ofFn (n := n) fun i => s.committed i.1
  let dirty := Array.ofFn (n := n) fun i => s.dirty i.1
  let purgeReq := Array.ofFn (n := n) fun i => s.purgeReq i.1
  let acc := Array.ofFn (n := n) fun i => s.acc i.1
  let zero := Array.ofFn (n := n) fun i => s.zero i.1
  let pc := Array.ofFn (n := agents) fun a => s.pc a.1
  let init := State.init c
  let tab {α : Type} (arr : Array α) (d : Nat → α) : Nat → α := fun i => arr.getD i (d i)
  { owner := tab owner init.owner, committed := tab committed init.committed,
    dirty := tab dirty init.dirty, purgeReq := tab purgeReq init.purgeReq, acc := tab acc init.acc,
    zero := tab zero init.zero, pc := tab pc init.pc, stat := s.stat }

def Arena.act (ar : Arena) (agents : Nat) (a : Act) : Except String Arena := do
  match step ar.cfg ar.s a with
  | none => throw s!"the commit model refuses {repr a}"
  | some s =>
    let steps := ar.steps + 1
    let s := if steps % tabulateEvery == 0 then tabulate ar.cfg agents s else s
    return { ar with s, steps }

def Replay.arena (r : Replay) (addr : Nat) : Except String Arena :=
  match r.arenas.get? addr with
  | some ar => pure ar
  | none => throw s!"arena 0x{String.ofList (Nat.toDigits 16 addr)} was never registered"

/-- The model slice of an event's slice, and the agent holding it. -/
def Arena.holder (ar : Arena) (slice : Nat) : Except String (Nat × Agent) := do
  if slice < ar.info then throw s!"slice {slice} is one of the arena's info slices"
  let i := slice - ar.info
  match ar.s.owner i with
  | some a => pure (i, a)
  | none => throw s!"slice {slice} is held by no one"

/-- The result an agent's recorded runs give slice `i` for operations of `kind`. -/
def Arena.runResult (ar : Arena) (a : Agent) (kind i : Nat) : Option Bool :=
  ((ar.runs.getD a #[]).toList.find? fun r =>
    r.kind == kind && r.st ≤ i + ar.info && i + ar.info < r.st + r.n).map (·.result)

def Replay.event (r : Replay) (e : Ev) : Except String Replay := do
  let a := e.args
  let agents := r.nextAgent
  match e.op with
  | "carena" =>
    let info := a[2]!
    if a[1]! ≤ info then throw "carena: no slices after the info slices"
    let cfg : Cfg := { slices := a[1]! - info, overcommit := a[3]! == 1, pinned := a[4]! == 1,
                       initZero := a[5]! == 1, eager := a[6]! == 1, purgeDecommits := a[7]! == 1 }
    return { r with arenas := r.arenas.insert a[0]! { cfg, info, s := State.init cfg } }
  | "cclaim" =>
    let ar ← r.arena a[0]!
    if a[1]! < ar.info then throw "cclaim: a claim of info slices"
    let g := r.nextAgent
    let ar ← ar.act (agents + 1) (.claim g (a[1]! - ar.info) a[2]! (a[3]! == 1))
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.insert g #[] } : Arena),
                    nextAgent := g + 1 }
  | "crun" =>
    let ar ← r.arena a[0]!
    let (_, g) ← ar.holder a[1]!
    let run : Run := { st := a[1]!, n := a[2]!, kind := a[3]!, result := a[4]! == 1 }
    let ar' : Arena := { ar with runs := ar.runs.insert g ((ar.runs.getD g #[]).push run) }
    return { r with arenas := r.arenas.insert a[0]! ar' }
  | "csetup" =>
    let mut ar ← r.arena a[0]!
    let (i0, g) ← ar.holder a[1]!
    let .setup st n cmt partly _ _ _ _ := ar.s.pc g | throw "csetup: the claim is not being set up"
    if st != i0 then throw "csetup: not the start of the claim"
    for k in [:n] do
      let i := st + k
      -- Rust must commit exactly the slices the model commits, and decommit
      -- exactly the ones it decommits.
      let commitRun := ar.runResult g 0 i
      let decommitRun := ar.runResult g 1 i
      if cmt && commitRun.isSome == ar.s.committed i then
        throw s!"slice {i + ar.info}: Rust {if commitRun.isSome then "commits a committed slice" else "skips the commit of an uncommitted slice"}"
      if !cmt && decommitRun.isSome != (partly && ar.s.committed i) then
        throw s!"slice {i + ar.info}: Rust {if decommitRun.isSome then "decommits a slice the model keeps" else "skips a decommit the model makes"}"
      -- A commit made now reports zero as its run did; a decommit made now
      -- leaves memory committed if its run did not decommit.
      let rep := commitRun.getD false
      let keep := !(decommitRun.getD true)
      ar ← ar.act agents (.setupNext g rep keep)
    -- Commits after a decommit left memory committed (`commit_uncommitted_runs`).
    if !cmt then
      for k in [:n] do
        let i := st + k
        if let some rep := ar.runResult g 0 i then
          if !ar.s.committed i then ar ← ar.act agents (.commitRest g i rep)
    let .setup _ _ _ _ _ iz fresh _ := ar.s.pc g | throw "csetup: setup did not finish"
    let allC := allIn st n ar.s.committed
    if allC != (a[2]! == 1) then
      throw s!"Rust reports initially_committed {a[2]! == 1}, the model {allC}"
    if a[3]! == 1 && !(iz || fresh) then
      throw "Rust reports the range zeroed, which the model does not prove"
    ar ← ar.act agents (.toPage g)
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.insert g #[] } : Arena) }
  | "cextend" =>
    let mut ar ← r.arena a[0]!
    let (_, g) ← ar.holder a[1]!
    for _ in [:a[2]!] do
      ar ← ar.act agents (.extend g false)
    return { r with arenas := r.arenas.insert a[0]! ar }
  | "crelease" =>
    let mut ar ← r.arena a[0]!
    let (_, g) ← ar.holder a[1]!
    let .page _ n sc := ar.s.pc g | throw "crelease: not a page"
    let want := sc.getD 0
    if a[2]! != want then throw s!"Rust reconciles {a[2]!} slices, the model {want}"
    ar ← ar.act agents (.release g)
    for _ in [:n] do
      ar ← ar.act agents (.reconcileNext g)
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.insert g #[] } : Arena) }
  | "csched" =>
    let mut ar ← r.arena a[0]!
    let (_, g) ← ar.holder a[1]!
    let .scheduling st n _ := ar.s.pc g | throw "csched: the range is not being given back"
    let how : Sched ← match a[3]! with
      | 0 => pure .skip | 1 => pure .now | 2 => pure .later
      | _ => throw "csched: unknown purge mode"
    for k in [:n] do
      let run := ar.runResult g 2 (st + k)
      if how == .now && run.isSome != ar.s.committed (st + k) then
        throw s!"slice {st + k + ar.info}: Rust's purge {if run.isSome then "touches an uncommitted slice" else "skips a committed slice"}"
      let keep := !(run.getD true)
      ar ← ar.act agents (.scheduleNext g how keep)
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.insert g #[] } : Arena) }
  | "cfree" =>
    let ar ← r.arena a[0]!
    let (_, g) ← ar.holder a[1]!
    let ar ← ar.act agents (.free g)
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.erase g } : Arena) }
  | "cpclaim" =>
    let ar ← r.arena a[0]!
    if a[1]! < ar.info then throw "cpclaim: a claim of info slices"
    let g := r.nextAgent
    let ar ← ar.act (agents + 1) (.drain g (a[1]! - ar.info) a[2]!)
    let ar ← ar.act (agents + 1) (.purgeClaim g true)
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.insert g #[] } : Arena),
                    nextAgent := g + 1 }
  | "cpfree" =>
    let mut ar ← r.arena a[0]!
    let (_, g) ← ar.holder a[1]!
    let .purging st n _ := ar.s.pc g | throw "cpfree: not a purge"
    for k in [:n] do
      let run := ar.runResult g 2 (st + k)
      if run.isSome != ar.s.committed (st + k) then
        throw s!"slice {st + k + ar.info}: Rust's purge {if run.isSome then "touches an uncommitted slice" else "skips a committed slice"}"
      let keep := !(run.getD true)
      ar ← ar.act agents (.purgeNext g keep)
    ar ← ar.act agents (.purgeFree g)
    return { r with arenas := r.arenas.insert a[0]! ({ ar with runs := ar.runs.erase g } : Arena) }
  | op => throw s!"unknown commit operation `{op}`"

/-- Replay the commit events of a trace. On success, the number of model steps. -/
def replay (evs : Array Ev) : Except String Nat := do
  let mut r : Replay := {}
  for e in evs do
    if Rimalloc.Trace.isCommitOp e.op then
      match r.event e with
      | .ok r' => r := r'
      | .error msg => throw s!"{showEv e}\n  {msg}"
  return r.arenas.fold (fun acc _ ar => acc + ar.steps) 0

end Rimalloc.CommitTrace
