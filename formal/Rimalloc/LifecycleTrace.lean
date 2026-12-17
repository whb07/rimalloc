import Rimalloc.Trace
import Rimalloc.Model.Lifecycle
import Rimalloc.Spec.Arith

/-!
# Replaying rimalloc's page-queue steps through the queue model

The `l…` events of a trace (`src/allocator/model_trace.rs`) record each queue
operation of a thread heap. This replays them through
`Rimalloc.Model.Lifecycle.step`, one model instance per thread heap, and
rejects the run if a step's guard refuses it or if what Rust reports differs
from the model: a page's in-full flag and retire countdown after each
operation, and each touched queue's count, first page and direct-cache entry,
and the heap's page count. The model's theorems (`Proofs/Lifecycle.lean`)
then hold for the run.

Pages and heaps are named by address. A page event carries
`heap page inFull retire`, then:

| op | extra args | model |
|---|---|---|
| `lpush` | queue atEnd | `fresh` (`push_page_front`, atEnd 0) or `reclaim` (`push_page_back`, atEnd 1) |
| `lselect` | | `select` (`move_to_front`, `reset_retire_expire`) |
| `ltofull` | | `toFull` (`QueuedPage::into_full`) |
| `lunfull` | | `unfull` (`QueuedPage::unfull`) |
| `lremove` | | `destroy` (`PageQueuePtr::remove`; the page leaves the heap) |
| `lretire` | | `set_retire_expire`: `retire` (from 0), `tick` (one less, still positive) or `unretire` (to 0) |

`lteardown heap` is `teardown`; `lobs heap queue count first direct pages`
checks one queue (`first` and `direct` are 0 for none / the empty page).
-/

namespace Rimalloc.LifecycleTrace

open Rimalloc.Model.Lifecycle
open Rimalloc.Trace (Ev showEv isLifecycleOp)

/-- rimalloc's queues: size classes `1 .. BIN_HUGE - 1`, then huge and full;
classes of at most `SMALL_SIZE_MAX` (128 words) are in the direct cache. -/
def cfg : Cfg :=
  { bins := Rimalloc.Spec.Arith.binHuge - 1, small := fun q => Rimalloc.Spec.Arith.size q ≤ 128 }

structure Heap where
  s : State := State.init
  pages : Std.HashSet Nat := {}
  steps : Nat := 0

/-- How many steps may wrap the state's functions before it is tabulated. -/
def tabulateEvery : Nat := 32

/-- The state as table lookups over the pages met so far and the queues. -/
def Heap.tabulate (h : Heap) : State := Id.run do
  let s := h.s
  let mut mode : Std.HashMap Nat Mode := {}
  let mut home : Std.HashMap Nat Nat := {}
  let mut loc : Std.HashMap Nat Nat := {}
  let mut inFull : Std.HashMap Nat Bool := {}
  let mut retire : Std.HashMap Nat Nat := {}
  for p in h.pages do
    mode := mode.insert p (s.mode p)
    home := home.insert p (s.home p)
    loc := loc.insert p (s.loc p)
    inFull := inFull.insert p (s.inFull p)
    retire := retire.insert p (s.retire p)
  let queues := (List.range (cfg.full + 1)).toArray.map s.queues
  let direct := (List.range (cfg.full + 1)).toArray.map s.direct
  return { mode := fun p => mode.getD p .out, home := fun p => home.getD p 0,
           loc := fun p => loc.getD p 0, inFull := fun p => inFull.getD p false,
           retire := fun p => retire.getD p 0, queues := fun q => queues.getD q [],
           direct := fun q => direct.getD q none }

def Heap.act (h : Heap) (p : Option Nat) (a : Act) : Except String Heap := do
  let some s' := step cfg h.s a | throw s!"the queue model refuses {repr a}"
  let pages := match p with | some p => h.pages.insert p | none => h.pages
  let h := { h with s := s', pages, steps := h.steps + 1 }
  return if h.steps % tabulateEvery == 0 then { h with s := h.tabulate } else h

def check (what : String) (rust model : Nat) : Except String Unit :=
  unless rust == model do throw s!"Rust reports {what} {rust}, the model {model}"

structure Replay where
  heaps : Std.HashMap Nat Heap := {}
  steps : Nat := 0

def Replay.event (r : Replay) (e : Ev) : Except String Replay := do
  let heap := e.args[0]!
  let h := r.heaps.getD heap {}
  let h ← match e.op with
    | "lteardown" => h.act none .teardown
    | "lobs" =>
      let q := e.args[1]!
      let l := h.s.queues q
      check s!"queue {q}'s count" e.args[2]! l.length
      check s!"queue {q}'s first page" e.args[3]! (l.head?.getD 0)
      if cfg.direct q then check s!"queue {q}'s direct-cache page" e.args[4]! ((h.s.direct q).getD 0)
      let total := (List.range (cfg.full + 1)).foldl (fun n q => n + (h.s.queues q).length) 0
      check "the heap's page count" e.args[5]! total
      pure h
    | op =>
      let p := e.args[1]!
      let a ← match op with
        | "lpush" => pure (if e.args[5]! == 0 then Act.fresh p e.args[4]! else Act.reclaim p e.args[4]!)
        | "lselect" => pure (.select p)
        | "ltofull" => pure (.toFull p)
        | "lunfull" => pure (.unfull p)
        | "lremove" => pure (.destroy p)
        | "lretire" =>
          let old := h.s.retire p
          let new := e.args[3]!
          pure (if new == 0 then .unretire p
            else if old == 0 then .retire p new
            else if new + 1 == old then .tick p
            else .retire p new)
        | _ => throw s!"unknown queue event {op}"
      let h ← h.act (some p) a
      check s!"page {p}'s in-full flag" e.args[2]! (if h.s.inFull p then 1 else 0)
      check s!"page {p}'s retire countdown" e.args[3]! (h.s.retire p)
      pure h
  return { heaps := r.heaps.insert heap h, steps := r.steps + 1 }

/-- Replay a whole trace's queue events. On success, the number of events. -/
def replay (evs : Array Ev) : Except String Nat := do
  let mut r : Replay := {}
  for e in evs do
    if isLifecycleOp e.op then
      r ← (r.event e).mapError fun msg => s!"{showEv e}: {msg}"
  return r.steps

end Rimalloc.LifecycleTrace
