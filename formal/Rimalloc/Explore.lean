import Rimalloc.Model.Invariant
import Rimalloc.Model.Heap
import Std.Data.HashMap

/-!
# Bounded exhaustive exploration of the L2 model

`lake exe explore` enumerates every reachable state of small instances of
`Rimalloc.Model.step` (a few threads, page ids, blocks and slices) and
checks:

* no step races (the publication views);
* the protocol invariants that `Rimalloc.Proofs.Protocol` proves in general,
  including that a free slice's message carries every access to its last page.

It then drops one acquire or release at a time from mimalloc's orderings,
and checks that a race or a broken invariant appears exactly when the dropped
ordering is in `requiredOrders`. It prints each failure as a trace: the trace
shows why that ordering is needed. `Rimalloc.Proofs.Protocol` proves that
`requiredOrders` suffices for every instance size.

It also checks that deliberately broken protocols are caught. Last, it
explores the model with heaps (`Rimalloc.Model.hstep`). Each part of the heap
precondition, dropped in turn, must be caught, and from every state of a
delete the walk must be able to finish.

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
  slices : Nat
  /-- Block sizes a page may be created with. -/
  bsizes : List Nat := [1]

/-- Each slice holds `blocks` bytes, so a one-slice page fits blocks of size 1. -/
def Inst.cfg (i : Inst) : Cfg := ⟨i.threads, i.blocks, i.pages, i.slices, i.blocks⟩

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
  born : Array Bool
  areas : Array (Nat × Nat)
  bsizes : Array Nat
  priors : Array (List Nat)
  owners : Array (Option Nat)
  lastOccs : Array (Option Nat)
  slicemsgs : Array Bool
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
    msgs := (ps.flatMap fun p => ls.flatMap fun l => [s.msgTf p l, s.msgBit p l]).toArray
    born := (ps.map s.born).toArray
    areas := (ps.map s.area).toArray
    bsizes := (ps.map s.bsize).toArray
    priors := (ps.map s.prior).toArray
    owners := ((List.range i.slices).map s.sliceOwner).toArray
    lastOccs := ((List.range i.slices).map s.lastOcc).toArray
    slicemsgs := ((List.range i.slices).flatMap fun j => ls.map (s.msgSlice j)).toArray }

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
      | some k => n.msgs.getD ((p * nl + k) * 2) true
      | none => true
    msgBit := fun p l => match li l with
      | some k => n.msgs.getD ((p * nl + k) * 2 + 1) true
      | none => true
    msgSlice := fun j l => match li l with
      | some k => n.slicemsgs.getD (j * nl + k) true
      | none => true
    born := fun p => n.born.getD p false
    area := fun p => n.areas.getD p (0, 0)
    bsize := fun p => n.bsizes.getD p 0
    prior := fun p => n.priors.getD p []
    sliceOwner := fun j => n.owners.getD j none
    lastOcc := fun j => n.lastOccs.getD j none }

def actions (i : Inst) : List Act := Id.run do
  let mut out := []
  for t in List.range i.threads do
    for p in List.range i.pages do
      for st in List.range i.slices do
        for n in List.range (i.slices - st) do
          for bs in i.bsizes do
            out := out ++ [.init t p st (n + 1) bs]
      out := out ++ [.release t p, .alloc t p 1 1, .collect t p, .collectPartly t p,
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
  for j in List.range i.slices do
    match s.sliceOwner j with
    | some p =>
      if s.mode p = .dead then return some s!"slice {j} held by dead page {p}"
      if j ∉ sliceRange (s.area p).1 (s.area p).2 then
        return some s!"slice {j} held by page {p} outside its run"
    | none =>
      if let some q := s.lastOcc j then
        if (locs i.cfg q).any fun l => !s.msgSlice j l then
          return some s!"free slice {j} does not carry every access to its last page {q}: the next page on it would race"
  for p in List.range i.pages do
    if s.mode p ≠ .dead then
      for j in sliceRange (s.area p).1 (s.area p).2 do
        if s.sliceOwner j ≠ some p then return some s!"live page {p} does not hold its slice {j}"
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


/-- A system to explore: its initial state, its actions, its step function
and its checks, with a finite key for each state. -/
structure Sys (S A K : Type) [BEq K] [Hashable K] where
  init : S
  acts : List A
  next : S → A → Option (S × Bool)
  key : S → K
  unkey : K → S
  bad : S → Option String

structure Result (A : Type) where
  states : Nat
  failure : Option (String × List A)

/-- Breadth-first search of all reachable states, up to `limit` states. -/
def explore {S A K : Type} [BEq K] [Hashable K] (sys : Sys S A K) (limit : Nat := 3000000) :
    IO (Result A) := do
  let k0 := sys.key sys.init
  let mut parent : Std.HashMap K (Option (K × A)) := Std.HashMap.emptyWithCapacity 1024
  parent := parent.insert k0 none
  let mut frontier : Array K := #[k0]
  let trace := fun (parent : Std.HashMap K (Option (K × A))) (k : K) => Id.run do
    let mut out : List A := []
    let mut cur := k
    for _ in List.range 10000 do
      match parent.getD cur none with
      | some (pk, a) => out := a :: out; cur := pk
      | none => break
    return out
  while !frontier.isEmpty do
    let mut next : Array K := #[]
    for k in frontier do
      let s := sys.unkey k
      for a in sys.acts do
        match sys.next s a with
        | none => pure ()
        | some (s', race) =>
          if race then
            return { states := parent.size, failure := some ("data race", trace parent k ++ [a]) }
          let k' := sys.key s'
          if !parent.contains k' then
            parent := parent.insert k' (some (k, a))
            if let some msg := sys.bad (sys.unkey k') then
              return { states := parent.size, failure := some (msg, trace parent k') }
            if parent.size ≥ limit then
              return { states := parent.size, failure := some ("state limit reached", []) }
            next := next.push k'
    frontier := next
    if (← IO.getEnv "EXPLORE_VERBOSE").isSome then
      IO.eprintln s!"  layer done: {parent.size} states, frontier {frontier.size}"
  return { states := parent.size, failure := none }

/-- A step function of the page protocol, possibly broken on purpose. -/
abbrev StepFn := Cfg → Orders → State → Act → Option Out

def coreSys (i : Inst) (stepFn : StepFn) (ord : Orders) : Sys State Act Snap where
  init := State.init
  acts := actions i
  next s a := (stepFn i.cfg ord s a).map fun o => (o.s, o.race)
  key := snap i
  unkey := unsnap i
  bad := violation i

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

/-! ## Heaps -/

structure HSnap where
  core : Snap
  heapOfs : Array Nat
  heaps : Array HeapState
  oss : Array Bool
  deriving BEq, Hashable

/-- Heap 0 is the main heap, heap 1 the one deleted. -/
def heapIds : List Nat := [0, 1]

def hsnap (i : Inst) (s : HState) : HSnap :=
  { core := snap i s.toState
    heapOfs := ((List.range i.pages).map s.heapOf).toArray
    heaps := (heapIds.map s.heap).toArray
    oss := ((List.range i.pages).map s.os).toArray }

def hunsnap (i : Inst) (n : HSnap) : HState :=
  { unsnap i n.core with
    heapOf := fun p => n.heapOfs.getD p 0
    heap := fun h => n.heaps.getD h .live
    os := fun p => n.oss.getD p false }

def hactions (i : Inst) : List HAct := Id.run do
  let mut out := ((actions i).filter fun a => match a with | .init _ _ _ _ _ => false | _ => true).map .core
  for t in List.range i.threads do
    for p in List.range i.pages do
      for h in heapIds do
        for st in List.range i.slices do
          for n in List.range (i.slices - st) do
            for bs in i.bsizes do
              out := out ++ [.init t p h false st (n + 1) bs, .init t p h true st (n + 1) bs]
      out := out ++ [.delClaim t p, .delMove t p, .delDestroy t p]
    out := out ++ [.delStart t 1 false, .delStart t 1 true, .delFinish t 1]
  return out

/-- Can thread `d`, by steps of its walk alone, finish deleting heap `h`? -/
def canFinish (i : Inst) (stepFn : Cfg → Orders → HState → HAct → Option HOut) (s : HState)
    (d : Tid) (h : HeapId) : Bool := Id.run do
  let walk : List HAct := (List.range i.pages).flatMap (fun p =>
    [.delClaim d p, .delMove d p, .delDestroy d p, .core (.unmap d p), .core (.release d p)])
    ++ [.delFinish d h]
  let mut seen : Std.HashMap HSnap Unit := {}
  let mut todo : Array HState := #[s]
  for _ in List.range 1000 do
    match todo.back? with
    | none => return false
    | some cur =>
      todo := todo.pop
      if cur.heap h = .deleted then return true
      for a in walk do
        if let some o := stepFn i.cfg mimallocOrders cur a then
          let k := hsnap i o.s
          if !seen.contains k then
            seen := seen.insert k ()
            todo := todo.push o.s
  return false

/-- The page-protocol checks, and those of the heap walk. -/
def hviolation (i : Inst) (stepFn : Cfg → Orders → HState → HAct → Option HOut) (s : HState) :
    Option String := Id.run do
  if let some msg := violation i s.toState then return some msg
  for h in heapIds do
    if let .deleting d _ := s.heap h then
      if !canFinish i stepFn s d h then return some s!"the walk of heap {h} cannot finish"
  for p in List.range i.pages do
    if s.mode p ≠ .dead then
      match s.heap (s.heapOf p) with
      | .deleted => return some s!"live page {p} in a deleted heap"
      | .deleting d _ =>
        for t in List.range i.threads do
          if s.pc t = .claiming p ∨ s.pc t = .rearm p then
            return some s!"thread {t} claims page {p} of a heap being deleted"
          if s.anchor t p ≠ none ∧ t ≠ d then
            return some s!"thread {t} is collecting page {p} of a heap being deleted"
        match s.holder p, s.mode p with
        | some t, .theap t' => if t ≠ d ∧ t ≠ t' then return some s!"page {p} held by {t} during delete"
        | some t, _ => if t ≠ d then
            return some s!"abandoned page {p} held by {t} during delete: the walk's claim fails"
        | none, _ => pure ()
      | .live => pure ()
  return none

abbrev HStepFn := Cfg → Orders → HState → HAct → Option HOut

def heapSys (i : Inst) (stepFn : HStepFn) : Sys HState HAct HSnap where
  init := HState.init
  acts := hactions i
  next s a := (stepFn i.cfg mimallocOrders s a).map fun o => (o.s, o.race)
  key := hsnap i
  unkey := hunsnap i
  bad := hviolation i stepFn

/-- Run a page-protocol step on a page of a heap being deleted, as if the
heap were live. -/
def bypass (c : Cfg) (ord : Orders) (s : HState) (a : Act) : Option HOut :=
  match s.heap (s.heapOf a.page) with
  | .deleting _ _ => (step c ord s.toState a).map fun o => ⟨s.withCore o.s, o.race⟩
  | _ => hstep c ord s (.core a)

/-- Broken on purpose: the program frees a block of the heap during the walk. -/
def freeDuringDelete : HStepFn := fun c ord s a =>
  match a with
  | .core (.push t p b) => bypass c ord s (.push t p b)
  | .core (.freeLocal t p b) => bypass c ord s (.freeLocal t p b)
  | _ => hstep c ord s a

/-- Broken on purpose: another thread frees a block of the heap through the
atomic protocol (a remote free) during the walk. -/
def pushDuringDelete : HStepFn := fun c ord s a =>
  match a with
  | .core (.push t p b) => bypass c ord s (.push t p b)
  | _ => hstep c ord s a

/-- Broken on purpose: a thread allocates in the heap during the walk. -/
def allocDuringDelete : HStepFn := fun c ord s a =>
  match a with
  | .core (.alloc t p sz al) => bypass c ord s (.alloc t p sz al)
  | .core (.extend t p n) => bypass c ord s (.extend t p n)
  | .core (.find t p) => bypass c ord s (.find t p)
  | .core (.claim t p) => bypass c ord s (.claim t p)
  | .core (.rearm t p) => bypass c ord s (.rearm t p)
  | _ => hstep c ord s a

/-- Broken on purpose: the walk starts while an allocation or free in the
heap is in progress. -/
def notQuiescent : HStepFn := fun c ord s a =>
  match a with
  | .delStart d h destroy =>
    if h ≠ 0 ∧ s.heap h = .live ∧ d < c.threads then
      some ⟨{ s with
        heap := upd s.heap h (.deleting d destroy)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }, false⟩
    else none
  | _ => hstep c ord s a

/-- Broken on purpose: the walk starts while the heap still has a live OS
page, which it will not visit. -/
def osPageLeft : HStepFn := fun c ord s a =>
  match a with
  | .delStart d h destroy =>
    let s' := { s with os := fun _ => false }
    if h ≠ 0 ∧ s.heap h = .live ∧ d < c.threads ∧ quiescent c s' h then
      some ⟨{ s with
        heap := upd s.heap h (.deleting d destroy)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }, false⟩
    else none
  | _ => hstep c ord s a

/-- Broken on purpose: the walk refuses pages the deleting thread already
holds, so it cannot take over pages from its own theap. -/
def skipOwnPages : HStepFn := fun c ord s a =>
  match a with
  | .delClaim d p => if s.holder p = some d then none else hstep c ord s a
  | _ => hstep c ord s a

/-- Broken on purpose: nothing makes the threads' earlier work on the heap
visible to the deleting thread. -/
def noHandOver : HStepFn := fun c ord s a =>
  match a with
  | .delStart d h destroy =>
    if h ≠ 0 ∧ s.heap h = .live ∧ d < c.threads ∧ quiescent c s h then
      some ⟨{ s with heap := upd s.heap h (.deleting d destroy) }, false⟩
    else none
  | _ => hstep c ord s a

/-- Broken on purpose: the program uses a block of a heap being destroyed. -/
def useDuringDestroy : HStepFn := fun c ord s a =>
  match a with
  | .core (.use t p b) => bypass c ord s (.use t p b)
  | _ => hstep c ord s a

def showTrace {A : Type} [Repr A] (tr : List A) : String :=
  String.intercalate "\n      " (tr.map fun a => reprStr a)

def main (args : List String) : IO UInt32 := do
  -- A: one page, two blocks. B: two page ids on one slice, so a page's
  -- memory is reused by the next page.
  let instA : Inst := { threads := 2, pages := 1, blocks := 2, slices := 1 }
  let inst : Inst := { threads := 2, pages := 2, blocks := 1, slices := 1 }
  let mut failed := false
  let core := !args.contains "--heap-only"
  if core then
   IO.println "instance A: 2 threads, 1 page id, 2 blocks; B: 2 threads, 2 page ids on 1 slice, 1 block"
   for (name, i, ord) in [("A, mimalloc orderings", instA, mimallocOrders),
       ("A, required orderings", instA, requiredOrders), ("B, mimalloc orderings", inst, mimallocOrders),
       ("B, required orderings", inst, requiredOrders)] do
     let r ← explore (coreSys i step ord)
     match r.failure with
     | none => IO.println s!"[ok] {name}: {r.states} states, no race, invariants hold"
     | some (msg, tr) =>
       failed := true
       IO.println s!"[FAIL] {name}: {msg} after {r.states} states\n      {showTrace tr}"
   IO.println "\nweakening one required ordering at a time (instance B):"
   for site in Site.all do
     for dropAcq in [true, false] do
       let base := mimallocOrders site
       if (dropAcq && base.acq) || (!dropAcq && base.rel) then
         let r ← explore (coreSys inst step (weaken mimallocOrders site dropAcq))
         let what := if dropAcq then "acquire" else "release"
         let needed := if dropAcq then (requiredOrders site).acq else (requiredOrders site).rel
         match r.failure, needed with
         | some (msg, tr), true =>
           IO.println s!"  [needed] {reprStr site} {what}: {msg} in {tr.length} steps\n      {showTrace tr}"
         | none, false =>
           IO.println s!"  [not needed] {reprStr site} {what}: no race in {r.states} states"
         | some (msg, _), false =>
           failed := true
           IO.println s!"  [FAIL] {reprStr site} without {what}: {msg}"
         | none, true =>
           failed := true
           IO.println s!"  [FAIL] {reprStr site} {what} is in requiredOrders but no race was found"
   IO.println "\nbroken protocols must be caught:"
   for (name, fn) in [("push ignores the owned bit", brokenPush), ("unabandon does not wait", brokenUnmap)] do
     let r ← explore (coreSys inst fn mimallocOrders)
     match r.failure with
     | some (msg, tr) => IO.println s!"  [caught] {name}: {msg}\n      {showTrace tr}"
     | none =>
       failed := true
       IO.println s!"  [MISSED] {name}"
  let hinst : Inst := { threads := 2, pages := 1, blocks := 2, slices := 1 }
  IO.println s!"\nheap delete and destroy ({hinst.threads} threads, {hinst.pages} page, {hinst.blocks} blocks, main heap and one more):"
  let r ← explore (heapSys hinst hstep)
  match r.failure with
  | none => IO.println s!"  [ok] {r.states} states, no race, invariants hold"
  | some (msg, tr) =>
    failed := true
    IO.println s!"  [FAIL] {msg} after {r.states} states\n      {showTrace tr}"
  IO.println "\neach part of the heap precondition is needed, and the walk must be able to finish:"
  for (name, fn) in [("a block is freed during the walk", freeDuringDelete),
      ("a block is freed remotely (atomic push only) during the walk", pushDuringDelete),
      ("the heap is allocated in during the walk", allocDuringDelete),
      ("the walk starts while a free or claim is in progress", notQuiescent),
      ("the walk starts while the heap has a live OS page", osPageLeft),
      ("the walk cannot claim the deleting thread's own pages", skipOwnPages),
      ("earlier work on the heap is not handed over", noHandOver),
      ("a block is used while the heap is destroyed", useDuringDestroy)] do
    let r ← explore (heapSys hinst fn)
    match r.failure with
    | some (msg, tr) => IO.println s!"  [caught] {name}: {msg}\n      {showTrace tr}"
    | none =>
      failed := true
      IO.println s!"  [MISSED] {name}"
  return if failed then 1 else 0

end Rimalloc.Explore

def main (args : List String) : IO UInt32 := Rimalloc.Explore.main args
