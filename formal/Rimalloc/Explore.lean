import Rimalloc.Model.Invariant
import Std.Data.HashMap

/-!
# Bounded exhaustive exploration of the L2 model

`lake exe explore` enumerates every reachable state of small instances of
`Rimalloc.Model.step` (a few threads, pages and blocks) and checks:

* no step races (the publication views);
* the protocol invariants that `Rimalloc.Proofs.Protocol` proves in general.

It then drops one acquire or release at a time from mimalloc's orderings
and checks that a race appears exactly when the dropped ordering is in
`requiredOrders`. Each race is printed as a trace: it shows why that ordering
is needed. `Rimalloc.Proofs.Protocol` proves that `requiredOrders` suffices
for every instance size. Last, it checks that deliberately broken protocols
are caught.

This is a sanity check of the model, not a proof: it only looks at small
instances.
-/

namespace Rimalloc.Explore

open Rimalloc.Model

/-- The size of an explored instance. -/
structure Inst where
  threads : Nat
  pages : Nat
  blocks : Nat

def Inst.cfg (i : Inst) : Cfg := ⟨i.threads, i.blocks⟩

def Inst.locs (i : Inst) : List Loc :=
  (List.range i.pages).flatMap fun p => pageLocs i.cfg p ++ accLocs i.cfg p

/-- A state tabulated over the instance's finite domain. -/
structure Snap where
  pages : Array Page
  modes : Array Mode
  holders : Array (Option Nat)
  bits : Array Bool
  pcs : Array Pc
  anchors : Array (Option Nat)
  users : Array (Option Nat)
  views : Array Bool
  msgs : Array Bool
  deriving BEq, Hashable

def snap (i : Inst) (s : State) : Snap :=
  let ps := List.range i.pages
  let ts := List.range i.threads
  let ls := i.locs
  { pages := (ps.map s.page).toArray
    modes := (ps.map s.mode).toArray
    holders := (ps.map s.holder).toArray
    bits := (ps.map s.bit).toArray
    pcs := (ts.map s.pc).toArray
    anchors := (ts.flatMap fun t => ps.map (s.anchor t)).toArray
    users := (ps.flatMap fun p => (List.range i.blocks).map (s.user p)).toArray
    views := (ts.flatMap fun t => ls.map (s.view t)).toArray
    msgs := (ps.flatMap fun p => ls.flatMap fun l => [s.msgTf p l, s.msgBit p l, s.msgArena p l]).toArray }

/-- Rebuild a state from its table, so that its functions are array
lookups instead of ever longer chains of updates. -/
def unsnap (i : Inst) (n : Snap) : State :=
  let per := 2 + i.blocks + i.threads
  let nl := i.pages * per
  let li (l : Loc) : Option Nat := match l with
    | .hdr p => if p < i.pages then some (p * per) else none
    | .fields p => if p < i.pages then some (p * per + 1) else none
    | .blk p b => if p < i.pages ∧ b < i.blocks then some (p * per + 2 + b) else none
    | .acc t p => if p < i.pages ∧ t < i.threads then some (p * per + 2 + i.blocks + t) else none
  { page := fun p => n.pages.getD p (Page.empty 0)
    mode := fun p => n.modes.getD p .dead
    holder := fun p => n.holders.getD p none
    bit := fun p => n.bits.getD p false
    pc := fun t => n.pcs.getD t .idle
    anchor := fun t p => if p < i.pages then n.anchors.getD (t * i.pages + p) none else none
    user := fun p b => if b < i.blocks then n.users.getD (p * i.blocks + b) none else none
    view := fun t l => match li l with
      | some k => n.views.getD (t * nl + k) true
      | none => true
    msgTf := fun p l => match li l with
      | some k => n.msgs.getD ((p * nl + k) * 3) true
      | none => true
    msgBit := fun p l => match li l with
      | some k => n.msgs.getD ((p * nl + k) * 3 + 1) true
      | none => true
    msgArena := fun p l => match li l with
      | some k => n.msgs.getD ((p * nl + k) * 3 + 2) true
      | none => true }

def actions (i : Inst) : List Act := Id.run do
  let mut out := []
  for t in List.range i.threads do
    for p in List.range i.pages do
      out := out ++ [.init t p, .release t p, .alloc t p, .collect t p, .collectPartly t p,
        .moveLocal t p, .abandon t p, .map t p, .unmap t p, .reclaim t p, .unown t p,
        .find t p, .claim t p, .rearm t p]
      for n in List.range i.blocks do
        out := out ++ [.extend t p (n + 1)]
      for b in List.range i.blocks do
        out := out ++ [.freeLocal t p b, .push t p b, .use t p b]
        for u in List.range i.threads do
          if u ≠ t then out := out ++ [.handoff t u p b]
  return out

/-- The protocol invariants, checked on every reachable state. Returns the
first one that fails. -/
def violation (i : Inst) (s : State) : Option String := Id.run do
  let ts := List.range i.threads
  for p in List.range i.pages do
    let pg := s.page p
    let readers := ts.filter fun t => s.pc t = .claiming p ∨ s.pc t = .rearm p
    if readers.length > 1 then return some s!"two claimers on page {p}"
    if s.bit p ∧ s.mode p ≠ .mapped then return some s!"bit set but page {p} not mapped"
    if !readers.isEmpty ∧ (s.mode p ≠ .mapped ∨ s.bit p) then
      return some s!"claimer on page {p} that is not mapped with its bit clear"
    if s.mode p = .mapped ∧ !s.bit p ∧ readers.isEmpty then
      return some s!"page {p} mapped with its bit clear and no claimer: unabandon would wait forever"
    match s.mode p with
    | .dead =>
      if s.holder p ≠ none then return some s!"dead page {p} has a holder"
      if (List.range i.blocks).any (fun b => s.user p b ≠ none) then
        return some s!"dead page {p} has a block in use"
    | m =>
      for b in List.range i.blocks do
        if (s.user p b).isSome ≠ decide (b ∈ pg.allocated) then
          return some s!"page {p} block {b}: user and allocated disagree"
      if pg.used ≠ pg.allocated.length + pg.tf.length then
        return some s!"page {p} lost its used count"
      if (List.range (i.blocks + 1)).any fun b =>
          pg.blocks.count b ≠ (if b < pg.capacity then 1 else 0) then
        return some s!"page {p} lost its partition invariant"
      match m, s.holder p with
      | .theap t, h => if h ≠ some t then return some s!"page {p} in theap {t} but held by {h}"
      | .claimed, none => return some s!"claimed page {p} has no holder"
      | _, none =>
        if pg.allocated.isEmpty then
          return some s!"page {p} has no holder and no allocated block: stranded"
      | _, _ => pure ()
  for t in ts do
    for p in List.range i.pages do
      match s.anchor t p with
      | some b =>
        if s.holder p ≠ some t then return some s!"thread {t} has an anchor in page {p} it does not hold"
        if b ∉ (s.page p).tf then return some s!"anchor {b} of thread {t} not on tf of page {p}"
      | none => pure ()
  return none


/-- A step function, possibly broken on purpose. -/
abbrev StepFn := Cfg → Orders → State → Act → Option Out

structure Result where
  states : Nat
  failure : Option (String × List Act)

/-- Breadth-first search of all reachable states, up to `limit` states. -/
def explore (i : Inst) (stepFn : StepFn) (ord : Orders) (limit : Nat := 3000000) : IO Result := do
  let acts := actions i
  let s0 := State.init
  let k0 := snap i s0
  let mut parent : Std.HashMap Snap (Option (Snap × Act)) := Std.HashMap.emptyWithCapacity 1024
  parent := parent.insert k0 none
  let mut frontier : Array Snap := #[k0]
  let trace := fun (parent : Std.HashMap Snap (Option (Snap × Act))) (k : Snap) => Id.run do
    let mut out : List Act := []
    let mut cur := k
    for _ in List.range 10000 do
      match parent.getD cur none with
      | some (pk, a) => out := a :: out; cur := pk
      | none => break
    return out
  while !frontier.isEmpty do
    let mut next : Array Snap := #[]
    for k in frontier do
      let s := unsnap i k
      for a in acts do
        match stepFn i.cfg ord s a with
        | none => pure ()
        | some o =>
          if o.race then
            return { states := parent.size, failure := some ("data race", trace parent k ++ [a]) }
          let k' := snap i o.s
          if !parent.contains k' then
            parent := parent.insert k' (some (k, a))
            let s' := unsnap i k'
            if let some msg := violation i s' then
              return { states := parent.size, failure := some (msg, trace parent k') }
            if parent.size ≥ limit then
              return { states := parent.size, failure := some ("state limit reached", []) }
            next := next.push k'
    frontier := next
    if (← IO.getEnv "EXPLORE_VERBOSE").isSome then
      IO.eprintln s!"  layer done: {parent.size} states, frontier {frontier.size}"
  return { states := parent.size, failure := none }

def weaken (ord : Orders) (site : Site) (dropAcq : Bool) : Orders := fun x =>
  if x = site then
    if dropAcq then { ord x with acq := false } else { ord x with rel := false }
  else ord x

/-- Broken on purpose: a remote free takes the owned bit even when someone
holds it (ignoring the bit returned by the CAS). -/
def brokenPush : StepFn := fun c ord s a =>
  match a, step c ord s a with
  | .push t p b, some o =>
    some { o with s := { o.s with
      holder := upd o.s.holder p (some t)
      anchor := upd o.s.anchor t (upd (o.s.anchor t) p (some b)) } }
  | _, r => r

/-- Broken on purpose: unabandon does not wait for the bit, so it can take
a mapped page out of the bitmap while a claimer is still looking at it. -/
def brokenUnmap : StepFn := fun c ord s a =>
  match a with
  | .unmap t p =>
    if s.holder p = some t ∧ s.mode p = .mapped then
      step c ord { s with bit := upd s.bit p true } a
    else none
  | _ => step c ord s a

def showTrace (tr : List Act) : String :=
  String.intercalate "\n      " (tr.map fun a => reprStr a)

def main : IO UInt32 := do
  let inst : Inst := ⟨2, 1, 2⟩
  let mut failed := false
  IO.println s!"instance: {inst.threads} threads, {inst.pages} page, {inst.blocks} blocks"
  for (name, ord) in [("mimalloc orderings", mimallocOrders), ("required orderings", requiredOrders)] do
    let r ← explore inst step ord
    match r.failure with
    | none => IO.println s!"[ok] {name}: {r.states} states, no race, invariants hold"
    | some (msg, tr) =>
      failed := true
      IO.println s!"[FAIL] {name}: {msg} after {r.states} states\n      {showTrace tr}"
  IO.println "\nweakening one required ordering at a time:"
  for site in Site.all do
    for dropAcq in [true, false] do
      let base := mimallocOrders site
      if (dropAcq && base.acq) || (!dropAcq && base.rel) then
        let r ← explore inst step (weaken mimallocOrders site dropAcq)
        let what := if dropAcq then "acquire" else "release"
        let needed := if dropAcq then (requiredOrders site).acq else (requiredOrders site).rel
        match r.failure, needed with
        | some ("data race", tr), true =>
          IO.println s!"  [needed] {reprStr site} {what}: race in {tr.length} steps\n      {showTrace tr}"
        | none, false =>
          IO.println s!"  [not needed] {reprStr site} {what}: no race in {r.states} states"
        | some (msg, _), _ =>
          failed := true
          IO.println s!"  [FAIL] {reprStr site} without {what}: {msg}"
        | none, true =>
          failed := true
          IO.println s!"  [FAIL] {reprStr site} {what} is in requiredOrders but no race was found"
  IO.println "\nbroken protocols must be caught:"
  for (name, fn) in [("push ignores the owned bit", brokenPush), ("unabandon does not wait", brokenUnmap)] do
    let r ← explore inst fn mimallocOrders
    match r.failure with
    | some (msg, tr) => IO.println s!"  [caught] {name}: {msg}\n      {showTrace tr}"
    | none =>
      failed := true
      IO.println s!"  [MISSED] {name}"
  return if failed then 1 else 0

end Rimalloc.Explore

def main : IO UInt32 := Rimalloc.Explore.main
