import Rimalloc.Explore
import Rimalloc.Model.Commit

/-!
# Bounded exploration of the commit model

`lake exe explore --commit-only` enumerates every reachable state of small
instances of `Rimalloc.Model.Commit.step`, in every arena configuration, and
checks the invariants `Rimalloc.Proofs.Commit` proves. It then runs versions
of the step function with bugs rimalloc has had (and two it could have), and
requires each to be caught.
-/

namespace Rimalloc.Explore.Commit

open Rimalloc.Model.Commit
open Rimalloc.Explore (Sys explore showTrace)
open Rimalloc.Model (upd)

/-- Agents in an explored instance. -/
def agents : Nat := 2

/-- Every action an instance can take. -/
def actions (c : Cfg) : Array Act := Id.run do
  let mut out : Array Act := #[]
  let bools := [false, true]
  for a in [:agents] do
    for st in [:c.slices] do
      for n in [1 : c.slices - st + 1] do
        for cmt in bools do out := out.push (.claim a st n cmt)
        out := out.push (.drain a st n)
    for rep in bools do
      for keep in bools do out := out.push (.setupNext a rep keep)
      out := out.push (.extend a rep)
      for i in [:c.slices] do out := out.push (.commitRest a i rep)
    for i in [:c.slices] do out := out.push (.use a i)
    for how in [Sched.skip, .now, .later] do
      for keep in bools do out := out.push (.scheduleNext a how keep)
    for keep in bools do out := out.push (.purgeNext a keep)
    for ok in bools do out := out.push (.purgeClaim a ok)
    out := out ++ #[.toPage a, .release a, .reconcileNext a, .free a, .purgeFree a]
  return out

/-- A state as tables over the instance's slices and agents. -/
structure Snap where
  owner : Array (Option Nat)
  committed : Array Bool
  dirty : Array Bool
  purgeReq : Array Bool
  acc : Array Bool
  zero : Array Bool
  pc : Array Pc
  stat : Int
  deriving BEq, Hashable

def snap (c : Cfg) (s : State) : Snap :=
  let n := c.slices
  { owner := Array.ofFn (n := n) fun i => s.owner i.1
    committed := Array.ofFn (n := n) fun i => s.committed i.1
    dirty := Array.ofFn (n := n) fun i => s.dirty i.1
    purgeReq := Array.ofFn (n := n) fun i => s.purgeReq i.1
    acc := Array.ofFn (n := n) fun i => s.acc i.1
    zero := Array.ofFn (n := n) fun i => s.zero i.1
    pc := Array.ofFn (n := agents) fun a => s.pc a.1
    stat := s.stat }

def unsnap (c : Cfg) (n : Snap) : State :=
  let init := State.init c
  let tab {α : Type} (arr : Array α) (d : Nat → α) : Nat → α := fun i => arr.getD i (d i)
  { owner := tab n.owner init.owner
    committed := tab n.committed init.committed
    dirty := tab n.dirty init.dirty
    purgeReq := tab n.purgeReq init.purgeReq
    acc := tab n.acc init.acc
    zero := tab n.zero init.zero
    pc := tab n.pc init.pc
    stat := n.stat }

/-- The range an agent's phase holds. -/
def held : Pc → Option (Nat × Nat)
  | .setup st n _ _ _ _ _ _ | .page st n _ | .releasing st n _ _ | .scheduling st n _
  | .purging st n _ => some (st, n)
  | .idle | .drained _ _ => none

/-- How many slices satisfy `f`. -/
def cnt (c : Cfg) (f : Nat → Bool) : Nat := (List.range c.slices).countP f

/-- The invariants of `Rimalloc.Proofs.Commit`, checked on a state. -/
def violation (c : Cfg) (s : State) : Option String := Id.run do
  let N := c.slices
  for i in [:N] do
    if s.committed i && !s.acc i then
      return some s!"slice {i} is marked committed but the OS has it decommitted"
    if s.purgeReq i && !s.dirty i then return some s!"slice {i} is marked for purge but not dirty"
    if !s.dirty i && !s.zero i then return some s!"slice {i} is not dirty but holds non-zero bytes"
    -- The owner of a slice holds it in its phase, and the phase's owner owns it.
    match s.owner i with
    | none =>
      if s.acc i && !s.committed i then
        return some s!"free slice {i} is committed but not marked: its commit leaks"
    | some a =>
      match held (s.pc a) with
      | some (st, n) =>
        if !inRange st n i then return some s!"slice {i} owned by agent {a} outside its range"
      | none => return some s!"slice {i} owned by agent {a}, which holds nothing"
  for a in [:agents] do
    if let some (st, n) := held (s.pc a) then
      for i in [st : st + n] do
        if s.owner i != some a then return some s!"agent {a} holds slice {i} it does not own"
    match s.pc a with
    | .setup st n _ _ _ iz fresh k =>
      for i in [st : st + n] do
        if iz && !s.zero i then
          return some s!"agent {a} would report slice {i} zero (never dirty), but it is not"
        if fresh && i < st + k && !s.zero i then
          return some s!"agent {a} would report slice {i} zero (fresh commit), but it is not"
        if i < st + k && !s.dirty i then return some s!"set-up slice {i} is not dirty"
    | .page st n sc | .releasing st n sc _ =>
      let k := match s.pc a with | .releasing _ _ _ k => k | _ => 0
      for i in [st : st + n] do
        if !s.dirty i then return some s!"page slice {i} is not dirty"
        match sc with
        | none =>
          if !s.committed i then return some s!"slice {i} of a committed page is not marked committed"
        | some b =>
          if i < st + b then
            if !s.acc i then return some s!"slice {i} the page commits on demand is not accessible"
            if s.committed i && !(i < st + k) then
              return some s!"slice {i} committed on demand is marked before release"
          else if s.acc i || s.committed i then
            return some s!"slice {i} beyond the page's commit bound is committed"
    | .scheduling st n _ | .purging st n _ =>
      for i in [st : st + n] do
        if !s.dirty i then return some s!"released slice {i} is not dirty"
    | _ => pure ()
  -- The accounting, where the code means it to balance.
  if c.overcommit && !c.pinned then
    if c.initZero then
      let want := cnt c fun i => s.acc i && s.dirty i
      if s.stat != want then
        return some s!"stats.committed is {s.stat}, but {want} committed slices are in use"
  else
    let want := cnt c fun i => s.acc i
    if s.stat != want then
      return some s!"stats.committed is {s.stat}, but {want} slices are committed"
  return none

abbrev StepFn := Cfg → State → Act → Option State

/-- Whether the code means `stats.committed` to balance in this
configuration. An overcommitting arena that was not zeroed charges its
committed slices again on every claim (as mimalloc does), so there it drifts. -/
def balanced (c : Cfg) : Bool := !(c.overcommit && !c.pinned && !c.initZero)

/-- The commit model as a system to explore. Where the accounting drifts, no
guard and no checked invariant reads `stat`, so it is set to 0 to keep the
instance finite. -/
def sys (c : Cfg) (stepFn : StepFn) (init : State) : Sys State Act Snap where
  init := init
  acts := actions c
  next s a := (stepFn c s a).map fun s' =>
    (if balanced c then s' else { s' with stat := 0 }, false)
  key := snap c
  unkey := unsnap c
  bad := violation c

/-! ## Bugs that must be caught -/

/-- d952a0d6: the no-commit path over a partly committed range cleared the
committed bits and their charge without decommitting anything. -/
def clearWithoutDecommit : StepFn := fun c s a =>
  match a with
  | .setupNext ag _ _ =>
    match s.pc ag with
    | .setup st n false true kept iz fresh k =>
      let i := st + k
      if k < n && s.committed i then
        let s1 := touch c s i
        some { s1 with committed := upd s1.committed i false, stat := s1.stat - 1,
                       pc := upd s.pc ag (.setup st n false true kept iz fresh (k + 1)) }
      else step c s a
    | _ => step c s a
  | _ => step c s a

/-- 97b9bb3b: a page that committed on demand did not reconcile its committed
slices when it was given back. -/
def noReconcile : StepFn := fun c s a =>
  match a with
  | .reconcileNext ag =>
    match s.pc ag with
    | .releasing st n sc k =>
      if k < n then
        some { s with pc := upd s.pc ag (if k + 1 = n then .scheduling st n 0
                                         else .releasing st n sc (k + 1)) }
      else none
    | _ => none
  | _ => step c s a

/-- Mark the range dirty before counting its first uses: nothing is charged. -/
def dirtyBeforeCount : StepFn := fun c s a =>
  match a with
  | .setupNext ag _ _ =>
    match s.pc ag with
    | .setup st _ _ _ _ _ _ k =>
      step c (if c.initZero then { s with dirty := upd s.dirty (st + k) true } else s) a
    | _ => step c s a
  | _ => step c s a

/-- Purge a drained range without claiming it first. -/
def purgeWithoutClaim : StepFn := fun c s a =>
  match a with
  | .purgeClaim ag true =>
    match s.pc ag with
    | .drained st n => some { s with pc := upd s.pc ag (.purging st n 0) }
    | _ => none
  | _ => step c s a

/-- 6ea87c89: with overcommit, the metadata guard page's decommit was charged
off again (and reserve did not round the arena size the way the allocation
did): the accounting starts off by some amount. -/
def offInit (c : Cfg) : State := { State.init c with stat := (State.init c).stat - 1 }

/-- Every arena configuration. -/
def configs (slices : Nat) : List Cfg := Id.run do
  let mut out := []
  for oc in [false, true] do
    for pin in [false, true] do
      for iz in [false, true] do
        for eager in [false, true] do
          for pd in [false, true] do
            out := out ++ [{ slices, overcommit := oc, pinned := pin, initZero := iz,
                             eager, purgeDecommits := pd }]
  return out

def main : IO Bool := do
  let slices := 3
  IO.println s!"commit model ({slices} slices, {agents} agents, every arena configuration):"
  let mut ok := true
  let mut states := 0
  for c in configs slices do
    if let some msg := violation c (State.init c) then
      ok := false
      IO.println s!"  [FAIL] {repr c}: the initial state: {msg}"
    let r ← explore (sys c step (State.init c))
    states := states + r.states
    if let some (msg, tr) := r.failure then
      ok := false
      IO.println s!"  [FAIL] {repr c}: {msg} after {r.states} states\n      {showTrace tr}"
  if ok then IO.println s!"  [ok] {states} states over {(configs slices).length} configurations, invariants hold"
  IO.println "\nbugs that must be caught:"
  -- The configuration each bug shows in: overcommit, not pinned, zeroed.
  let zeroed : Cfg := { slices, overcommit := true, pinned := false, initZero := true,
                        eager := true, purgeDecommits := true }
  let plain : Cfg := { zeroed with overcommit := false }
  let broken : List (String × Cfg × StepFn × State) := [
    ("d952a0d6: clear committed bits without decommitting", zeroed, clearWithoutDecommit, State.init zeroed),
    ("97b9bb3b: no partial-commit reconcile on release", { zeroed with eager := false }, noReconcile,
      State.init { zeroed with eager := false }),
    ("mark dirty before counting first uses", zeroed, dirtyBeforeCount, State.init zeroed),
    ("purge without claiming the range", plain, purgeWithoutClaim, State.init plain),
    ("6ea87c89: accounting off from arena creation", zeroed, step, offInit zeroed)]
  for (name, c, f, init) in broken do
    match violation c init with
    | some msg => IO.println s!"  [caught] {name}: {msg} (initial state)"
    | none =>
      let r ← explore (sys c f init)
      match r.failure with
      | some (msg, tr) => IO.println s!"  [caught] {name}: {msg}\n      {showTrace tr}"
      | none =>
        ok := false
        IO.println s!"  [MISSED] {name}"
  return ok

end Rimalloc.Explore.Commit
