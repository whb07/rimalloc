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

private instance : Inhabited Loc := ⟨.hdr 0⟩

/-- The size of an explored instance. -/
structure Inst where
  threads : Nat
  pages : Nat
  blocks : Nat
  slices : Nat
  /-- Block sizes a page may be created with. -/
  bsizes : List Nat := [1]
  /-- Bytes per slice; by default `blocks`, so a one-slice page fits blocks
  of size 1. -/
  sliceSize : Option Nat := none
  /-- How far into its block an allocation may point. -/
  adjs : List Nat := [0]
  /-- Writes to a page's thread-id word kept before further writes are cut
  off, to keep the instance finite. -/
  xcap : Nat := 3
  /-- Keep the words' full histories. If false, each history is collapsed to
  its latest write, seen by everyone: enough for the orderings, and much
  smaller. -/
  xfull : Bool := true

def Inst.cfg (i : Inst) : Cfg :=
  ⟨i.threads, i.blocks, i.pages, i.slices, i.sliceSize.getD i.blocks, i.slices⟩

/-- Precomputed geometry and location tables for an `Inst`, built once outside
the BFS loop so hot paths avoid allocating `Cfg` or `Loc` values. -/
structure InstPlan where
  inst : Inst
  cfg : Cfg
  per : Nat
  nl : Nat
  nm : Nat
  locs : Array Loc
  xwLocs : Array Loc

def Inst.plan (i : Inst) : InstPlan :=
  let cfg := i.cfg
  let per := 2 + i.blocks + i.threads
  let nl := i.pages * per
  let nm := 2 * i.pages + i.slices
  let locsArr := Id.run do
    let mut out : Array Loc := Array.emptyWithCapacity nl
    for p in [:i.pages] do
      for l in locs cfg p do
        out := out.push l
    return out
  let xwArr := Id.run do
    let mut out : Array Loc := Array.emptyWithCapacity (i.pages * i.xcap)
    for p in [:i.pages] do
      for k in [:i.xcap] do
        out := out.push (.xw p k)
    return out
  { inst := i, cfg, per, nl, nm, locs := locsArr, xwLocs := xwArr }

/-- A state tabulated over the instance's finite domain. Boolean tables are
packed into `Nat` bitmasks: `bits`/`born`/`pendings` store `true` as bit 1,
while view/message tables (`views`, `msgs`, `slicemsgs`, `xviews`, `xmsgs`)
store `false` as bit 1 so unseen/default `true` entries are zero bits. -/
structure Snap where
  pages : Array Page
  modes : Array Mode
  holders : Array (Option Nat)
  bits : Nat
  pcs : Array Pc
  anchors : Array (Option Nat)
  users : Array (Option Nat)
  views : Nat
  msgs : Nat
  born : Nat
  areas : Array (Nat × Nat)
  bsizes : Array Nat
  priors : Array (List Nat)
  owners : Array (Option Nat)
  lastOccs : Array (Option Nat)
  slicemsgs : Nat
  xhists : Array (List XWord)
  xowns : Array Nat
  boffs : Array Nat
  uadjs : Array Nat
  pendings : Nat
  pmaps : Array (Option Nat)
  pregs : Array Nat
  xviews : Nat
  xmsgs : Nat
  deriving BEq, Hashable

def snap (plan : InstPlan) (s : State) : Snap := Id.run do
  let i := plan.inst
  let nl := plan.nl
  let nm := plan.nm
  let locsArr := plan.locs
  let xwArr := plan.xwLocs
  let pages := Array.ofFn (n := i.pages) fun p => s.page p.1
  let modes := Array.ofFn (n := i.pages) fun p => s.mode p.1
  let holders := Array.ofFn (n := i.pages) fun p => s.holder p.1
  let pcs := Array.ofFn (n := i.threads) fun t => s.pc t.1
  let areas := Array.ofFn (n := i.pages) fun p => s.area p.1
  let bsizes := Array.ofFn (n := i.pages) fun p => s.bsize p.1
  let priors := Array.ofFn (n := i.pages) fun p => s.prior p.1
  let owners := Array.ofFn (n := i.slices) fun j => s.sliceOwner j.1
  let lastOccs := Array.ofFn (n := i.slices) fun j => s.lastOcc j.1
  let boffs := Array.ofFn (n := i.pages) fun p => s.boff p.1
  let pmaps := Array.ofFn (n := i.slices) fun j => s.pmap j.1
  let pregs := Array.ofFn (n := i.pages) fun p => s.preg p.1
  let mut bits : Nat := 0
  let mut born : Nat := 0
  for p in [:i.pages] do
    if s.bit p then bits := bits ||| (1 <<< p)
    if s.born p then born := born ||| (1 <<< p)
  let mut anchors : Array (Option Nat) := Array.emptyWithCapacity (i.threads * i.pages)
  for t in [:i.threads] do
    for p in [:i.pages] do
      anchors := anchors.push (s.anchor t p)
  let mut users : Array (Option Nat) := Array.emptyWithCapacity (i.pages * i.blocks)
  let mut uadjs : Array Nat := Array.emptyWithCapacity (i.pages * i.blocks)
  let mut pendings : Nat := 0
  for p in [:i.pages] do
    let pbase := p * i.blocks
    for b in [:i.blocks] do
      users := users.push (s.user p b)
      uadjs := uadjs.push (s.uadj p b)
      if s.pending p b then pendings := pendings ||| (1 <<< (pbase + b))
  let mut views : Nat := 0
  for t in [:i.threads] do
    let tbase := t * nl
    for k in [:nl] do
      if !s.view t locsArr[k]! then views := views ||| (1 <<< (tbase + k))
  let mut msgs : Nat := 0
  for q in [:i.pages] do
    let qbase := q * nl
    for k in [:nl] do
      let l := locsArr[k]!
      let idx := (qbase + k) * 2
      if !s.msgTf q l then msgs := msgs ||| (1 <<< idx)
      if !s.msgBit q l then msgs := msgs ||| (1 <<< (idx + 1))
  let mut slicemsgs : Nat := 0
  for j in [:i.slices] do
    let jbase := j * nl
    for k in [:nl] do
      if !s.msgSlice j locsArr[k]! then slicemsgs := slicemsgs ||| (1 <<< (jbase + k))
  let (xhists, xowns, xviews, xmsgs) :=
    if i.xfull then Id.run do
      let xhists := Array.ofFn (n := i.pages) fun p => s.xhist p.1
      let xowns := Array.ofFn (n := i.pages) fun p => s.xown p.1
      let mut xviews : Nat := 0
      let mut xmsgs : Nat := 0
      for p in [:i.pages] do
        let len := min xhists[p]!.length i.xcap
        let pbase := p * i.xcap
        for k in [:len] do
          let x := pbase + k
          let loc := xwArr[x]!
          for t in [:i.threads] do
            if !s.view t loc then xviews := xviews ||| (1 <<< (t * i.pages * i.xcap + x))
          let mbase := x * nm
          for q in [:i.pages] do
            if !s.msgTf q loc then xmsgs := xmsgs ||| (1 <<< (mbase + 2 * q))
            if !s.msgBit q loc then xmsgs := xmsgs ||| (1 <<< (mbase + 2 * q + 1))
          for j in [:i.slices] do
            if !s.msgSlice j loc then xmsgs := xmsgs ||| (1 <<< (mbase + 2 * i.pages + j))
      return (xhists, xowns, xviews, xmsgs)
    else
      let xhists := Array.ofFn (n := i.pages) fun p =>
        match (s.xhist p.1).getLast? with | some w => [w] | none => []
      (xhists, Array.replicate i.pages 0, 0, 0)
  return ⟨pages, modes, holders, bits, pcs, anchors, users, views, msgs, born,
    areas, bsizes, priors, owners, lastOccs, slicemsgs, xhists, xowns, boffs,
    uadjs, pendings, pmaps, pregs, xviews, xmsgs⟩

@[inline] private def lookupLoc (i : Inst) (per : Nat) (l : Loc)
    (onXw : Nat → Bool) (onLoc : Nat → Bool) : Bool :=
  match l with
  | .xw p k => if p < i.pages && k < i.xcap then onXw (p * i.xcap + k) else true
  | .hdr p => if p < i.pages then onLoc (p * per) else true
  | .fields p => if p < i.pages then onLoc (p * per + 1) else true
  | .blk p b => if p < i.pages && b < i.blocks then onLoc (p * per + 2 + b) else true
  | .acc t p => if p < i.pages && t < i.threads then onLoc (p * per + 2 + i.blocks + t) else true

/-- Rebuild a state from its table, so that its functions are array/bitmask
lookups instead of ever longer chains of updates. -/
def unsnap (plan : InstPlan) (n : Snap) : State :=
  let i := plan.inst
  let per := plan.per
  let nl := plan.nl
  let nm := plan.nm
  let xstride := i.pages * i.xcap
  { page := fun p => n.pages.getD p (Page.empty 0)
    mode := fun p => n.modes.getD p .dead
    holder := fun p => n.holders.getD p none
    bit := fun p => n.bits.testBit p
    pc := fun t => n.pcs.getD t .idle
    anchor := fun t p => if p < i.pages then n.anchors.getD (t * i.pages + p) none else none
    user := fun p b => if b < i.blocks then n.users.getD (p * i.blocks + b) none else none
    view := fun t l =>
      if t < i.threads then
        lookupLoc i per l
          (fun x => !n.xviews.testBit (t * xstride + x))
          (fun k => !n.views.testBit (t * nl + k))
      else true
    msgTf := fun q l =>
      if q < i.pages then
        lookupLoc i per l
          (fun x => !n.xmsgs.testBit (x * nm + 2 * q))
          (fun k => !n.msgs.testBit ((q * nl + k) * 2))
      else true
    msgBit := fun q l =>
      if q < i.pages then
        lookupLoc i per l
          (fun x => !n.xmsgs.testBit (x * nm + 2 * q + 1))
          (fun k => !n.msgs.testBit ((q * nl + k) * 2 + 1))
      else true
    msgSlice := fun j l =>
      if j < i.slices then
        lookupLoc i per l
          (fun x => !n.xmsgs.testBit (x * nm + 2 * i.pages + j))
          (fun k => !n.slicemsgs.testBit (j * nl + k))
      else true
    born := fun p => n.born.testBit p
    area := fun p => n.areas.getD p (0, 0)
    bsize := fun p => n.bsizes.getD p 0
    prior := fun p => n.priors.getD p []
    sliceOwner := fun j => n.owners.getD j none
    lastOcc := fun j => n.lastOccs.getD j none
    xhist := fun p => n.xhists.getD p []
    xown := fun p => n.xowns.getD p 0
    boff := fun p => n.boffs.getD p 0
    uadj := fun p b => if b < i.blocks then n.uadjs.getD (p * i.blocks + b) 0 else 0
    pending := fun p b => if b < i.blocks then n.pendings.testBit (p * i.blocks + b) else false
    pmap := fun j => n.pmaps.getD j none
    preg := fun p => n.pregs.getD p 0 }

def actions (i : Inst) : Array Act := Id.run do
  let mut out : Array Act := #[]
  for t in [:i.threads] do
    for p in [:i.pages] do
      for st in [:i.slices] do
        for n in [:i.slices - st] do
          for bs in i.bsizes do
            out := out.push (.init t p st (n + 1) bs 0)
      for adj in i.adjs do
        out := out.push (.alloc t p 1 1 adj)
      for a in #[.release t p, .collect t p, .collectPartly t p, .clearInterior t p,
          .moveLocal t p, .abandon t p, .map t p, .unmap t p, .reclaim t p, .unown t p,
          .find t p, .claim t p, .rearm t p] do
        out := out.push a
      for n in [:i.blocks] do
        out := out.push (.extend t p (n + 1))
      for b in [:i.blocks] do
        out := out.push (.push t p b)
        out := out.push (.use t p b)
        out := out.push (.markInterior t p b)
        for k in [:i.xcap] do
          out := out.push (.freeLocal t p b k)
        for u in [:i.threads] do
          if u ≠ t then out := out.push (.handoff t u p b)
  return out

/-- What a relaxed load of the thread-id word may decide (`ThreadId`):
`own p` checks that only the holder reads its own id on page `p`. -/
def xviolation (plan : InstPlan) (own : PageId → Bool) (s : State) : Option String := Id.run do
  let i := plan.inst
  let xwArr := plan.xwLocs
  for p in [:i.pages] do
    if s.mode p ≠ .dead then
      let xh := s.xhist p
      let len := xh.length
      if len > 0 then
        let pbase := p * i.xcap
        let mode := s.mode p
        let holder := s.holder p
        let ownP := own p
        for t in [:i.threads] do
          let mut minK : Nat := 0
          for off in [:len] do
            let j := len - 1 - off
            let loc := if j < i.xcap then xwArr[pbase + j]! else .xw p j
            if s.view t loc then
              minK := j
              break
          let mut k := minK
          for w in xh.drop minK do
            if ownP && w.tid = some t && !(holder = some t && mode = .theap t) then
              return some s!"thread {t} reads its own id (write {k}) in page {p}'s word without holding the page: its local free would race"
            if holder = some t && (w.tid ≠ mode.owner || w.mapped ≠ mode.isMappedW) then
              return some s!"the holder {t} of page {p} reads a stale owner or mapped flag (write {k})"
            for b in [:i.blocks] do
              if s.user p b = some t && !s.pending p b && 0 < s.uadj p b && !w.interior then
                return some s!"thread {t} holds an interior pointer into page {p} but reads the interior flag clear"
            k := k + 1
  for j in [:i.slices] do
    let pm := s.pmap j
    for q in [:i.pages] do
      let st := (s.area q).1
      if (pm = some q) ≠ (s.mode q ≠ .dead ∧ st ≤ j ∧ j < st + s.preg q) then
        return some s!"the page map entry of slice {j} is wrong for page {q}"
  return none

/-- The protocol invariants, checked on every reachable state. Returns the
first one that fails. -/
def violation (plan : InstPlan) (s : State) (own : PageId → Bool := fun _ => true) :
    Option String := Id.run do
  if let some msg := xviolation plan own s then return some msg
  let i := plan.inst
  let locsArr := plan.locs
  for j in [:i.slices] do
    match s.sliceOwner j with
    | some p =>
      if s.mode p = .dead then return some s!"slice {j} held by dead page {p}"
      let (st, n) := s.area p
      if !(st ≤ j && j < st + n) then
        return some s!"slice {j} held by page {p} outside its run"
    | none =>
      if let some q := s.lastOcc j then
        if q < i.pages then
          let qbase := q * plan.per
          for off in [:plan.per] do
            if !s.msgSlice j locsArr[qbase + off]! then
              return some s!"free slice {j} does not carry every access to its last page {q}: the next page on it would race"
        else if (locs plan.cfg q).any fun l => !s.msgSlice j l then
          return some s!"free slice {j} does not carry every access to its last page {q}: the next page on it would race"
  for p in [:i.pages] do
    if s.mode p ≠ .dead then
      let (st, n) := s.area p
      for j in [st : st + n] do
        if s.sliceOwner j ≠ some p then return some s!"live page {p} does not hold its slice {j}"
  for p in [:i.pages] do
    let pg := s.page p
    let mut readers : Nat := 0
    for t in [:i.threads] do
      if s.pc t = .claiming p || s.pc t = .rearm p then readers := readers + 1
    if readers > 1 then return some s!"two claimers on page {p}"
    if s.bit p && s.mode p ≠ .mapped then return some s!"bit set but page {p} not mapped"
    if readers > 0 && (s.mode p ≠ .mapped || s.bit p) then
      return some s!"claimer on page {p} that is not mapped with its bit clear"
    if s.mode p = .mapped && !s.bit p && readers = 0 then
      return some s!"page {p} mapped with its bit clear and no claimer: unabandon would wait forever"
    match s.mode p with
    | .dead =>
      if s.holder p ≠ none then return some s!"dead page {p} has a holder"
      for b in [:i.blocks] do
        if s.user p b ≠ none then
          return some s!"dead page {p} has a block in use"
    | m =>
      for b in [:i.blocks] do
        if (s.user p b).isSome ≠ decide (b ∈ pg.allocated) then
          return some s!"page {p} block {b}: user and allocated disagree"
      if pg.used ≠ pg.allocated.length + pg.tf.length then
        return some s!"page {p} lost its used count"
      for b in [:i.blocks + 1] do
        let cnt := pg.free.count b + pg.localFree.count b + pg.tf.count b + pg.allocated.count b
        if cnt ≠ (if b < pg.capacity then 1 else 0) then
          return some s!"page {p} lost its partition invariant"
      match m, s.holder p with
      | .theap t, h => if h ≠ some t then return some s!"page {p} in theap {t} but held by {h}"
      | .claimed, none => return some s!"claimed page {p} has no holder"
      | _, none =>
        if pg.allocated.isEmpty then
          return some s!"page {p} has no holder and no allocated block: stranded"
      | _, _ => pure ()
  for t in [:i.threads] do
    for p in [:i.pages] do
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
  acts : Array A
  next : S → A → Option (S × Bool)
  key : S → K
  unkey : K → S
  bad : S → Option String

structure Result (A : Type) where
  states : Nat
  failure : Option (String × List A)

private def tracePath {A K : Type} [BEq K] [Hashable K]
    (parent : Std.HashMap K (Option (K × A))) (k : K) : List A := Id.run do
  let mut out : List A := []
  let mut cur := k
  for _ in [:10000] do
    match parent.getD cur none with
    | some (pk, a) => out := a :: out; cur := pk
    | none => break
  return out

@[specialize] private def expandLayer {S A K : Type} [BEq K] [Hashable K]
    (sys : Sys S A K) (limit : Nat) (frontier : Array K)
    (parent : Std.HashMap K (Option (K × A))) :
    Std.HashMap K (Option (K × A)) × Array K × Option (String × List A) := Id.run do
  let mut parent := parent
  let mut next : Array K := Array.emptyWithCapacity frontier.size
  for k in frontier do
    let s := sys.unkey k
    for a in sys.acts do
      match sys.next s a with
      | none => pure ()
      | some (s', race) =>
        if race then
          return (parent, next, some ("data race", tracePath parent k ++ [a]))
        let k' := sys.key s'
        let (seen, parent') := parent.containsThenInsertIfNew k' (some (k, a))
        parent := parent'
        if !seen then
          if let some msg := sys.bad (sys.unkey k') then
            return (parent, next, some (msg, tracePath parent k'))
          if parent.size ≥ limit then
            return (parent, next, some ("state limit reached", []))
          next := next.push k'
  return (parent, next, none)

/-- Breadth-first search of all reachable states, up to `limit` states. -/
@[specialize] def explore {S A K : Type} [BEq K] [Hashable K] (sys : Sys S A K)
    (limit : Nat := 3000000) : IO (Result A) := do
  let verbose := (← IO.getEnv "EXPLORE_VERBOSE").isSome
  let k0 := sys.key sys.init
  let mut parent : Std.HashMap K (Option (K × A)) := Std.HashMap.emptyWithCapacity 1024
  parent := parent.insert k0 none
  let mut frontier : Array K := #[k0]
  while !frontier.isEmpty do
    let (parent', next, fail) := expandLayer sys limit frontier parent
    parent := parent'
    if let some f := fail then
      return { states := parent.size, failure := some f }
    frontier := next
    if verbose then
      IO.eprintln s!"  layer done: {parent.size} states, frontier {frontier.size}"
  return { states := parent.size, failure := none }

/-- A step function of the page protocol, possibly broken on purpose. -/
abbrev StepFn := Cfg → Orders → State → Act → Option Out

@[inline] private def xhistExceeds (pages xcap : Nat) (xhist : PageId → List XWord) : Bool :=
  Nat.any pages fun p _ => (xhist p).length > xcap

def coreSys (i : Inst) (stepFn : StepFn) (ord : Orders) : Sys State Act Snap :=
  let plan := i.plan
  { init := State.init
    acts := actions i
    next := fun s a => match stepFn plan.cfg ord s a with
      | some o => if xhistExceeds i.pages i.xcap o.s.xhist then none else some (o.s, o.race)
      | none => none
    key := snap plan
    unkey := unsnap plan
    bad := violation plan }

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

/-- Broken on purpose: `free`'s local-path load of `xthread_id` may return
any write in the page's history, ignoring what the thread already knows is
overwritten (violating modification-order coherence). -/
def incoherentFree : StepFn := fun c ord s a =>
  match a with
  | .freeLocal t p _ _ =>
    let s' := { s with view := upd s.view t fun l =>
      match l with | .xw q _ => if q = p then false else s.view t l | _ => s.view t l }
    (step c ord s' a).map fun o =>
      { o with s := { o.s with view := upd o.s.view t ((o.s.view t).join (s.view t)) } }
  | _ => step c ord s a

/-! ## Heaps -/

abbrev HStepFn := Cfg → Orders → HState → HAct → Option HOut

structure HSnap where
  core : Snap
  heapOfs : Array Nat
  heaps : Array HeapState
  oss : Nat
  deriving BEq, Hashable

/-- Heap 0 is the main heap, heap 1 the one destroyed. -/
def heapIds : List Nat := [0, 1]

def hsnap (plan : InstPlan) (s : HState) : HSnap := Id.run do
  let i := plan.inst
  let mut oss : Nat := 0
  for p in [:i.pages] do
    if s.os p then oss := oss ||| (1 <<< p)
  return { core := snap plan s.toState
           heapOfs := Array.ofFn (n := i.pages) fun p => s.heapOf p.1
           heaps := #[s.heap 0, s.heap 1]
           oss }

def hunsnap (plan : InstPlan) (n : HSnap) : HState :=
  { unsnap plan n.core with
    heapOf := fun p => n.heapOfs.getD p 0
    heap := fun h => n.heaps.getD h .live
    os := fun p => n.oss.testBit p }

def hactions (i : Inst) : Array HAct := Id.run do
  let mut out : Array HAct := #[]
  for a in actions i do
    match a with
    | .init .. => pure ()
    | _ => out := out.push (.core a)
  for t in [:i.threads] do
    for p in [:i.pages] do
      for h in heapIds do
        for st in [:i.slices] do
          for n in [:i.slices - st] do
            for bs in i.bsizes do
              out := out.push (.init t p h false st (n + 1) bs 0)
              out := out.push (.init t p h true st (n + 1) bs 0)
      out := out.push (.delClaim t p)
      out := out.push (.delDestroy t p)
    out := out.push (.delStart t 1)
    out := out.push (.delFinish t 1)
  return out

/-- Can thread `d`, by steps of its walk alone, finish destroying heap `h`? -/
def canFinish (plan : InstPlan) (stepFn : HStepFn) (s : HState)
    (d : Tid) (h : HeapId) : Bool := Id.run do
  if let some o := stepFn plan.cfg mimallocOrders s (.delFinish d h) then
    if o.s.heap h = .deleted then return true
  let i := plan.inst
  let mut seen : Std.HashMap HSnap Unit := {}
  let mut todo : Array HState := #[s]
  for _ in [:1000] do
    match todo.back? with
    | none => return false
    | some cur =>
      todo := todo.pop
      if cur.heap h = .deleted then return true
      if let some o := stepFn plan.cfg mimallocOrders cur (.delFinish d h) then
        if o.s.heap h = .deleted then return true
        let k := hsnap plan o.s
        let (has, seen') := seen.containsThenInsertIfNew k ()
        seen := seen'
        if !has then todo := todo.push o.s
      for p in [:i.pages] do
        for a in #[HAct.delClaim d p, .delDestroy d p,
            .core (.unmap d p), .core (.release d p)] do
          if let some o := stepFn plan.cfg mimallocOrders cur a then
            if o.s.heap h = .deleted then return true
            let k := hsnap plan o.s
            let (has, seen') := seen.containsThenInsertIfNew k ()
            seen := seen'
            if !has then todo := todo.push o.s
  return false

/-- The page-protocol checks, and those of the heap destroy walk. -/
def hviolation (plan : InstPlan) (stepFn : HStepFn) (s : HState) :
    Option String := Id.run do
  let ownCheck : PageId → Bool := fun p => !(s.heap (s.heapOf p)).isDestroying
  if let some msg := violation plan s.toState ownCheck then return some msg
  for h in heapIds do
    if let .destroying d := s.heap h then
      if !canFinish plan stepFn s d h then return some s!"the walk of heap {h} cannot finish"
  let i := plan.inst
  for p in [:i.pages] do
    if s.mode p ≠ .dead then
      match s.heap (s.heapOf p) with
      | .deleted => return some s!"live page {p} in a deleted heap"
      | .destroying d =>
        for t in [:i.threads] do
          if s.pc t = .claiming p || s.pc t = .rearm p then
            return some s!"thread {t} claims page {p} of a heap being destroyed"
          if s.anchor t p ≠ none && t ≠ d then
            return some s!"thread {t} is collecting page {p} of a heap being destroyed"
        match s.holder p, s.mode p with
        | some t, .theap t' => if t ≠ d && t ≠ t' then return some s!"page {p} held by {t} during destroy"
        | some t, _ => if t ≠ d then
            return some s!"abandoned page {p} held by {t} during destroy: the walk's claim fails"
        | none, _ => pure ()
      | .live => pure ()
  return none

def heapSys (i : Inst) (stepFn : HStepFn) : Sys HState HAct HSnap :=
  let plan := i.plan
  { init := HState.init
    acts := hactions i
    next := fun s a => match stepFn plan.cfg mimallocOrders s a with
      | some o => if xhistExceeds i.pages i.xcap o.s.xhist then none else some (o.s, o.race)
      | none => none
    key := hsnap plan
    unkey := hunsnap plan
    bad := hviolation plan stepFn }

/-- Run selected core steps directly on `step` when `cond` holds, bypassing
`allowed`. -/
def bypassWhen (cond : HState → Act → Bool) : HStepFn := fun c ord s a =>
  match a with
  | .core ca =>
    if cond s ca then (step c ord s.toState ca).map fun o => ⟨s.withCore o.s, o.race⟩
    else hstep c ord s a
  | _ => hstep c ord s a

/-- Broken on purpose: the program frees a block of the heap during the walk. -/
def freeDuringDestroy : HStepFn := bypassWhen fun s a =>
  (s.heap (s.heapOf a.page)).isDestroying && match a with
    | .push .. | .freeLocal .. => true | _ => false

/-- Broken on purpose: another thread frees a block of the heap through the
atomic protocol (a remote free) during the walk. -/
def pushDuringDestroy : HStepFn := bypassWhen fun s a =>
  (s.heap (s.heapOf a.page)).isDestroying && match a with | .push .. => true | _ => false

/-- Broken on purpose: a thread allocates in the heap during the walk. -/
def allocDuringDestroy : HStepFn := bypassWhen fun s a =>
  (s.heap (s.heapOf a.page)).isDestroying && match a with
    | .alloc .. | .extend .. | .find .. | .claim .. | .rearm .. => true | _ => false

/-- Broken on purpose: the walk starts while an allocation or free in the
heap is in progress. -/
def notQuiescent : HStepFn := fun c ord s a =>
  match a with
  | .delStart d h =>
    if h ≠ 0 ∧ s.heap h = .live ∧ d < c.threads then
      some ⟨{ s with
        heap := upd s.heap h (.destroying d)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }, false⟩
    else none
  | _ => hstep c ord s a

/-- Broken on purpose: the walk skips OS-backed pages (as upstream mimalloc
3.3.2 does when `visit_abandoned` is off), leaving a live OS page in the freed
heap. -/
def skipOsPages : HStepFn := fun c ord s a =>
  match a with
  | .delClaim _ p => if s.os p then none else hstep c ord s a
  | .delFinish d h =>
    match s.heap h with
    | .destroying d' =>
      if d = d' ∧ ((List.range c.pages).all fun p =>
          !(s.heapOf p == h) || s.mode p == .dead || s.os p) then
        some ⟨{ s with heap := upd s.heap h .deleted }, false⟩
      else none
    | _ => none
  | _ => hstep c ord s a

/-- Broken on purpose: the walk refuses pages the destroying thread already
holds, so it cannot take over pages from its own theap. -/
def skipOwnPages : HStepFn := fun c ord s a =>
  match a with
  | .delClaim d p => if s.holder p = some d then none else hstep c ord s a
  | _ => hstep c ord s a

/-- Broken on purpose: nothing makes the threads' earlier work on the heap
visible to the destroying thread. -/
def noHandOver : HStepFn := fun c ord s a =>
  match a with
  | .delStart .. => (hstep c ord s a).map fun o => ⟨{ o.s with view := s.view }, o.race⟩
  | _ => hstep c ord s a

/-- Broken on purpose: the program uses a block of a heap being destroyed. -/
def useDuringDestroy : HStepFn := bypassWhen fun s a =>
  (s.heap (s.heapOf a.page)).isDestroying && match a with | .use .. => true | _ => false

def showTrace {A : Type} [Repr A] (tr : List A) : String :=
  String.intercalate "\n      " (tr.map fun a => reprStr a)

/-- Explore `sys`, which must hold: print `[ok]` with `what` it showed, or
`[FAIL]` with the counterexample. Returns whether it held. -/
def expectHolds {S A K : Type} [BEq K] [Hashable K] [Repr A] (sys : Sys S A K)
    (what : String) : IO Bool := do
  let r ← explore sys
  match r.failure with
  | none =>
    IO.println s!"  [ok] {r.states} states, {what}"
    return true
  | some (msg, tr) =>
    IO.println s!"  [FAIL] {msg} after {r.states} states\n      {showTrace tr}"
    return false

/-- Explore `sys`, a deliberately broken system that must fail: print
`[caught]` (with the trace if `trace`) or `[MISSED]`. Returns whether it was
caught. -/
def expectCaught {S A K : Type} [BEq K] [Hashable K] [Repr A] (sys : Sys S A K)
    (name : String) (trace := false) : IO Bool := do
  let r ← explore sys
  match r.failure with
  | some (msg, tr) =>
    let tr := if trace then s!"\n      {showTrace tr}" else ""
    IO.println s!"  [caught] {name}: {msg}{tr}"
    return true
  | none =>
    IO.println s!"  [MISSED] {name}"
    return false

def main (args : List String) : IO UInt32 := do
  -- A: one page, two blocks. B: two page ids on one slice, so a page's
  -- memory is reused by the next page.
  let instA : Inst := { threads := 2, pages := 1, blocks := 2, slices := 1 }
  let inst : Inst := { threads := 2, pages := 2, blocks := 1, slices := 1, xfull := false }
  let mut failed := false
  -- The heap run reaches ~4.16 million states; `--limit N` sets its state
  -- limit.
  let limit := match args.dropWhile (· ≠ "--limit") with
    | _ :: n :: _ => n.toNat?.getD 6000000
    | _ => 6000000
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
   -- I: blocks of 2 bytes on 1-byte slices, so an allocation may point 1
   -- byte into its block (an interior pointer). `xcap := 5` covers a full
   -- init → abandon → map → unmap/reclaim + markInterior write cycle.
   let instI : Inst := { threads := 2, pages := 1, blocks := 1, slices := 2, bsizes := [2], sliceSize := some 1, adjs := [0, 1], xcap := 5 }
   IO.println "\nthe thread-id word and interior pointers (instance I: 2 threads, 1 page of one 2-byte block on two 1-byte slices, xcap 5):"
   for (name, i, ord) in [("I, mimalloc orderings", instI, mimallocOrders),
       ("I, required orderings", instI, requiredOrders)] do
     let r ← explore (coreSys i step ord)
     match r.failure with
     | none => IO.println s!"  [ok] {name}: {r.states} states, no race, invariants hold"
     | some (msg, tr) =>
       failed := true
       IO.println s!"  [FAIL] {name}: {msg} after {r.states} states\n      {showTrace tr}"
   IO.println "\nbroken protocols must be caught:"
   for (name, i, fn) in [("push ignores the owned bit", inst, brokenPush),
       ("unabandon does not wait", inst, brokenUnmap),
       ("the word's load may return a write the thread knows is overwritten", instA, incoherentFree)] do
     let r ← explore (coreSys i fn mimallocOrders)
     match r.failure with
     | some (msg, tr) => IO.println s!"  [caught] {name}: {msg}\n      {showTrace tr}"
     | none =>
       failed := true
       IO.println s!"  [MISSED] {name}"
  if args.contains "--core-only" then return if failed then 1 else 0
  let hinst : Inst := { threads := 2, pages := 1, blocks := 2, slices := 1 }
  IO.println s!"\nheap destroy ({hinst.threads} threads, {hinst.pages} page, {hinst.blocks} blocks, arena + OS pages, main heap and one more):"
  let r ← explore (heapSys hinst hstep) limit
  match r.failure with
  | none => IO.println s!"  [ok] as modelled: {r.states} states, no race, invariants hold"
  | some (msg, tr) =>
    failed := true
    IO.println s!"  [FAIL] as modelled: {msg} after {r.states} states\n      {showTrace tr}"
  IO.println "\neach part of the heap destroy precondition is needed, and the walk must handle OS and own pages:"
  for (name, fn) in [("a block is freed during the walk", freeDuringDestroy),
      ("a block is freed remotely (atomic push only) during the walk", pushDuringDestroy),
      ("the heap is allocated in during the walk", allocDuringDestroy),
      ("the walk starts while a free or claim is in progress", notQuiescent),
      ("the walk skips OS-backed pages", skipOsPages),
      ("the walk cannot claim the destroying thread's own pages", skipOwnPages),
      ("earlier work on the heap is not handed over", noHandOver),
      ("a block is used while the heap is destroyed", useDuringDestroy)] do
    let r ← explore (heapSys hinst fn) limit
    match r.failure with
    | some (msg, tr) => IO.println s!"  [caught] {name}: {msg}\n      {showTrace tr}"
    | none =>
      failed := true
      IO.println s!"  [MISSED] {name}"
  return if failed then 1 else 0

end Rimalloc.Explore
