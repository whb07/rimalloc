import Rimalloc.Explore
import Rimalloc.Model.Lifecycle

/-!
# Bounded exploration of the page-queue model

`lake exe explore --lifecycle-only` enumerates every reachable state of a
heap with two size classes (one small), the huge and full queues, and three
pages, and checks at every state what `Proofs/Lifecycle.lean` proves: each
owned page is in exactly one queue, its own or the full queue; the in-full
flag says which; and the direct cache names each small size class's first
page. Broken variants of the primitives must be caught.

It also searches for a page whose retire countdown is still set after it
left its size class's queue (`staleRetire`): reachable, as in mimalloc 3.3.2
(`README.md`, "What the statements do not say").
-/

namespace Rimalloc.Explore.Lifecycle

open Rimalloc.Model.Lifecycle
open Rimalloc.Explore (Sys explore showTrace)
open Rimalloc.Model (upd)

def pages : Nat := 3
def cfg : Cfg := { bins := 2, small := fun q => q == 1 }
/-- Queue numbers `0 .. full`. -/
def nq : Nat := cfg.full + 1

def actions : Array Act := Id.run do
  let mut out : Array Act := #[]
  for p in [:pages] do
    for q in [1:cfg.huge + 1] do
      out := out.push (.fresh p q)
      out := out.push (.reclaim p q)
    out := out ++ #[.select p, .toFull p, .unfull p, .destroy p, .abandon p, .retire p 2,
      .unretire p, .tick p]
  return out.push .teardown

structure Snap where
  mode : List Mode
  home : List Nat
  loc : List Nat
  inFull : List Bool
  retire : List Nat
  queues : List (List Nat)
  direct : List (Option Nat)
  deriving BEq, Hashable

def snap (s : State) : Snap :=
  { mode := (List.range pages).map s.mode, home := (List.range pages).map s.home,
    loc := (List.range pages).map s.loc, inFull := (List.range pages).map s.inFull,
    retire := (List.range pages).map s.retire, queues := (List.range nq).map s.queues,
    direct := (List.range nq).map s.direct }

def unsnap (n : Snap) : State :=
  { mode := fun p => n.mode.getD p .out, home := fun p => n.home.getD p 0,
    loc := fun p => n.loc.getD p 0, inFull := fun p => n.inFull.getD p false,
    retire := fun p => n.retire.getD p 0, queues := fun q => n.queues.getD q [],
    direct := fun q => n.direct.getD q none }

/-- The invariant of `Proofs/Lifecycle.lean`, checked. -/
def violation (s : State) : Option String := Id.run do
  for q in [:nq] do
    if !(s.queues q).Nodup then return some s!"queue {q} lists a page twice"
    if cfg.direct q && s.direct q != (s.queues q).head? then
      return some s!"the direct cache of queue {q} names {repr (s.direct q)}, not its first page"
    for p in [:pages] do
      if (s.queues q).contains p != (s.mode p == .owned && s.loc p == q) then
        return some s!"page {p} and queue {q} disagree on membership"
  for p in [:pages] do
    if s.inFull p != (s.mode p == .owned && s.loc p == cfg.full) then
      return some s!"page {p}'s in-full flag disagrees with its queue"
    if s.mode p == .owned && !(1 ≤ s.home p && s.home p ≤ cfg.huge &&
        (s.loc p == s.home p || s.loc p == cfg.full)) then
      return some s!"page {p} is in queue {s.loc p}, neither its own ({s.home p}) nor the full queue"
  return none

/-- A retire countdown left on a page outside its size class's queue. -/
def staleRetire (s : State) : Option String := Id.run do
  for p in [:pages] do
    if s.retire p > 0 && (s.mode p != .owned || s.loc p != s.home p) then
      return some s!"page {p} keeps retire countdown {s.retire p} outside its size class's queue"
  return none

abbrev StepFn := Cfg → State → Act → Option State

def sys (stepFn : StepFn) (bad : State → Option String) : Sys State Act Snap where
  init := State.init
  acts := actions
  next s a := (stepFn cfg s a).map fun s' => (s', false)
  key := snap
  unkey := unsnap
  bad := bad

/-- `push_back_node` reports no change of first page. -/
def noBackSync : StepFn := fun c s a =>
  match a with
  | .reclaim p q =>
    if s.mode p ≠ .owned ∧ 1 ≤ q ∧ q ≤ c.huge then
      let s' := ({ s with home := upd s.home p q } : State).place p q false
      some { s' with queues := upd s'.queues q (s'.queues q ++ [p]) }
    else none
  | _ => step c s a

/-- `remove` does not publish a changed first page. -/
def noUnlinkSync : StepFn := fun c s a =>
  match a with
  | .destroy p =>
    if s.mode p = .owned then
      some { s with queues := upd s.queues (s.loc p) ((s.queues (s.loc p)).erase p),
                    mode := upd s.mode p .out, loc := upd s.loc p 0, inFull := upd s.inFull p false }
    else none
  | _ => step c s a

/-- `into_full` without `set_in_full(true)`. -/
def noFullFlag : StepFn := fun c s a =>
  match a with
  | .toFull p =>
    if s.mode p = .owned ∧ s.loc p = s.home p then
      some ((s.move c (s.home p) c.full p).place p c.full false)
    else none
  | _ => step c s a

/-- `remove` without `set_in_full(false)`. -/
def removeKeepsFlag : StepFn := fun c s a =>
  match a with
  | .abandon p =>
    if s.mode p = .owned then
      let s' := s.leave c p .abandoned
      some { s' with inFull := upd s'.inFull p (s.inFull p) }
    else none
  | _ => step c s a

def main : IO Bool := do
  IO.println s!"page queues ({cfg.bins} size classes, {pages} pages):"
  let mut ok := true
  let r ← explore (sys step violation)
  match r.failure with
  | none => IO.println s!"  [ok] {r.states} states, one queue per page, flag and direct cache exact"
  | some (msg, tr) =>
    ok := false
    IO.println s!"  [FAIL] {msg} after {r.states} states\n      {showTrace tr}"
  for (name, f) in [("push_back does not publish a new first page", noBackSync),
                    ("remove does not publish a new first page", noUnlinkSync),
                    ("into_full does not set the in-full flag", noFullFlag),
                    ("remove keeps the in-full flag", removeKeepsFlag)] do
    let r ← explore (sys f violation)
    match r.failure with
    | some (msg, _) => IO.println s!"  [caught] {name}: {msg}"
    | none =>
      ok := false
      IO.println s!"  [MISSED] {name}"
  let r ← explore (sys step staleRetire)
  match r.failure with
  | some (msg, tr) => IO.println s!"  [finding] {msg}: {showTrace tr}"
  | none =>
    ok := false
    IO.println "  [MISSED] a stale retire countdown was expected to be reachable"
  return ok

end Rimalloc.Explore.Lifecycle
