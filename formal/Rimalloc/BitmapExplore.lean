import Rimalloc.Explore
import Rimalloc.Model.Bitmap

/-!
# Bounded exploration of the bitmap and chunkmap model

`lake exe explore --bitmap-only` enumerates every reachable state of a small
chunk (`Rimalloc.Model.Bitmap`) with three agents freeing, claiming across
two words, and checking the chunk empty, and checks that claims are
exclusive and the chunkmap never hides a set bit: at every state, each set
bit is published by the chunkmap word with its bit set, or is owed a
chunkmap write by an agent mid-operation; at a quiescent state, a chunk with
a set bit has its chunkmap bit set. Three broken protocols must be caught.
-/

namespace Rimalloc.Explore.Bitmap

open Rimalloc.Model.Bitmap
open Rimalloc.Explore (Sys explore showTrace)
open Rimalloc.Model (upd)

def agents : Nat := 3
def words : Nat := 2
def bits : Nat := 1
def cfg : Cfg := { nw := words, bits }
/-- Writes kept per word before exploration stops extending a history. -/
def hcap : Nat := 4

/-- Bitmasks over `bits` bits. -/
def masks : List Val := (List.range (2 ^ bits)).map fun m b => m.testBit b

def actions : Array Act := Id.run do
  let mut out : Array Act := #[]
  for a in [:agents] do
    for w in [:words] do
      for b in [:bits] do out := out.push (.free a w b)
    out := out.push (.freeMark a)
    out := out.push (.check a)
    for j in [:hcap + 1] do out := out.push (.read a j)
    out := out ++ #[.clearMark a, .restore a, .claim2 a, .remark a]
    for m1 in masks do
      for m2 in masks do
        if (List.range bits).any m1 && (List.range bits).any m2 then
          out := out.push (.claim1 a 0 m1 m2)
  return out

instance : Repr Act where
  reprPrec a _ := match a with
    | .free a w b => s!"free {a} {w} {b}"
    | .freeMark a => s!"freeMark {a}"
    | .check a => s!"check {a}"
    | .read a j => s!"read {a} {j}"
    | .clearMark a => s!"clearMark {a}"
    | .restore a => s!"restore {a}"
    | .claim1 a w m1 m2 =>
      s!"claim1 {a} {w} {(List.range bits).map m1} {(List.range bits).map m2}"
    | .claim2 a => s!"claim2 {a}"
    | .remark a => s!"remark {a}"

/-- A finite key for a state. -/
structure Snap where
  hist : List (List (List Bool))
  cm : Bool
  msg : List Nat
  view : List (List Nat)
  pc : List (Nat × Nat × Nat × Bool × List Bool × List Bool)
  owner : List (List (Option Nat))
  deriving BEq, Hashable

def valBits (v : Val) : List Bool := (List.range bits).map v
def ofBits (l : List Bool) : Val := fun b => l.getD b false

def pcKey : Pc → Nat × Nat × Nat × Bool × List Bool × List Bool
  | .idle => (0, 0, 0, false, [], [])
  | .freeing w b => (1, w, b, false, [], [])
  | .check1 k seen => (2, k, 0, seen, [], [])
  | .clearing => (3, 0, 0, false, [], [])
  | .check2 k seen => (4, k, 0, seen, [], [])
  | .recheck => (5, 0, 0, false, [], [])
  | .claiming w1 m1 m2 => (6, w1, 0, false, valBits m1, valBits m2)
  | .remark => (7, 0, 0, false, [], [])

def pcOf : Nat × Nat × Nat × Bool × List Bool × List Bool → Pc
  | (1, w, b, _, _, _) => .freeing w b
  | (2, k, _, seen, _, _) => .check1 k seen
  | (3, _, _, _, _, _) => .clearing
  | (4, k, _, seen, _, _) => .check2 k seen
  | (5, _, _, _, _, _) => .recheck
  | (6, w1, _, _, m1, m2) => .claiming w1 (ofBits m1) (ofBits m2)
  | (7, _, _, _, _, _) => .remark
  | _ => .idle

def snap (s : State) : Snap :=
  { hist := (List.range words).map fun w => (s.hist w).map valBits
    cm := s.cm
    msg := (List.range words).map s.msg
    view := (List.range agents).map fun a => (List.range words).map (s.view a)
    pc := (List.range agents).map fun a => pcKey (s.pc a)
    owner := (List.range words).map fun w => (List.range bits).map (s.owner w) }

def unsnap (n : Snap) : State :=
  { hist := fun w => (n.hist.getD w []).map ofBits
    cm := n.cm
    msg := fun w => n.msg.getD w 0
    view := fun a w => (n.view.getD a []).getD w 0
    pc := fun a => pcOf (n.pc.getD a (0, 0, 0, false, [], []))
    owner := fun w b => (n.owner.getD w []).getD b none }

/-- An agent mid-operation that will write the chunkmap bit having seen
write `k` of word `w`. -/
def covers (s : State) (a w k : Nat) : Bool :=
  s.view a w ≥ k &&
  match s.pc a with
  | .freeing _ _ | .recheck | .remark => true
  | .check2 j seen => j ≤ w || seen
  | _ => false

def violation (s : State) : Option String := Id.run do
  let mut quiet := true
  for a in [:agents] do
    if !(s.pc a).isIdle then quiet := false
  for w in [:words] do
    for b in [:bits] do
      let set := s.val w b
      if set && (s.owner w b).isSome then
        return some s!"bit {b} of word {w} is set and held"
      if set then
        let k := s.lastSet w b
        let ok := (s.cm && s.msg w ≥ k) || (List.range agents).any fun a => covers s a w k
        if !ok then
          return some s!"set bit {b} of word {w} is hidden: the chunkmap bit is clear and no one will set it"
        if quiet && !s.cm then
          return some s!"at rest, bit {b} of word {w} is set but the chunkmap bit is clear"
  return none

abbrev StepFn := Cfg → State → Act → Option State

def sys (stepFn : StepFn) (init : State) : Sys State Act Snap where
  init := init
  acts := actions
  next s a := (stepFn cfg s a).bind fun s' =>
    if (List.range words).any (fun w => (s'.hist w).length > hcap) then none else some (s', false)
  key := snap
  unkey := unsnap
  bad := violation

/-- Word 0's bit free; word 1's bit held by agent 0. -/
def init : State :=
  State.init cfg (fun w b => w == 0 && b == 0) (fun w b => if w == 1 && b == 0 then some 0 else none)

/-- The empty check without its re-read: it clears the chunkmap bit and stops. -/
def noRecheck : StepFn := fun c s a =>
  match a, s.pc a.agent with
  | .clearMark ag, .clearing => some { s.cmRmw ag false with pc := upd s.pc ag .idle }
  | _, _ => step c s a

/-- A relaxed chunkmap clear: it neither gains nor publishes views. -/
def relaxedClear : StepFn := fun c s a =>
  match a, s.pc a.agent with
  | .clearMark ag, .clearing => some { s with cm := false, pc := upd s.pc ag (.check2 0 false) }
  | _, _ => step c s a

/-- A roll-back that does not mark the chunk non-empty. -/
def noRemark : StepFn := fun c s a =>
  match a, s.pc a.agent with
  | .remark ag, .remark => some { s with pc := upd s.pc ag .idle }
  | _, _ => step c s a

def main : IO Bool := do
  IO.println s!"bitmap and chunkmap ({agents} agents, {words} words of {bits} bits, histories up to {hcap}):"
  let mut ok := true
  let r ← explore (sys step init)
  match r.failure with
  | none => IO.println s!"  [ok] {r.states} states, claims exclusive, no set bit hidden"
  | some (msg, tr) =>
    ok := false
    IO.println s!"  [FAIL] {msg} after {r.states} states\n      {showTrace tr}"
  for (name, f) in [("the empty check does not re-read", noRecheck),
                    ("the chunkmap clear is relaxed", relaxedClear),
                    ("a roll-back does not mark the chunk non-empty", noRemark)] do
    let r ← explore (sys f init)
    match r.failure with
    | some (msg, _) => IO.println s!"  [caught] {name}: {msg}"
    | none =>
      ok := false
      IO.println s!"  [MISSED] {name}"
  return ok

end Rimalloc.Explore.Bitmap
