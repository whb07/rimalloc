import Rimalloc.Explore
import Std.Data.HashMap

/-!
# Replaying rimalloc traces through the L2 model

A build of rimalloc with `--cfg rimalloc_model_trace` records, for each step
`CORRESPONDENCE.md` maps to a model action, one line of a trace file. This
module replays such a trace through `Rimalloc.Model.step` (under
`mimallocOrders`, the orderings rimalloc uses). A trace is accepted only if
every event is a step the model's guards allow and the counts Rust reports
agree with the model's. The run is then a run of the model, so the proved
invariants and race freedom hold for it (see "what replay checks" below).

Scenarios are in `tests/model_trace.rs`; `scripts/check-model-trace.sh` runs
them, replays their traces, and requires deliberately broken builds to be
rejected. Not traced: heap destroy, the `guarded` feature's guard pages, and
any page geometry or pointer arithmetic. Thread ids are the allocator's own,
which a new thread may reuse after another exits; the two then replay as one
model thread, which is sound because `join` orders them.

## The trace format

A header line `rimalloc-trace 1`, then one event per line:
`<seq> <thread> <op> <arg>...`, numbers in decimal or `0x` hex. `seq` is a
global stamp taken right after the event's atomic operation; `thread` is a
small number per thread. For the operations on a page's thread-free word
(`push`, `collect`, `claim`, `unown`) the operation and its stamp are one step
under a trace-only lock (`model_step!` in `core/src/allocator/model_trace.rs`),
so these events are in the order their operations took effect. The
operations, with the model action each becomes:

| op | args | model |
|---|---|---|
| `init` | page arena st n bs bo reserved | `init` on slices `st .. st+n-1` of arena `arena` |
| `release` | page | `release` |
| `alloc` | page block used | `alloc` (Rust's `used` after the pop is checked) |
| `interior` | page block adj | `markInterior`; `adj` is the pointer offset of the `alloc` just before it |
| `uninterior` | page | `clearInterior` |
| `free` | page block used | `freeLocal` |
| `collect` | page n used | `collect`, which must take `n` blocks |
| `partly` | page used | `collectPartly` |
| `movelocal` | page | `moveLocal` |
| `extend` | page n capacity | `extend` |
| `abandon`, `map`, `unmap`, `reclaim`, `unown`, `find`, `rearm` | page | the action of that name |
| `claim` | page ok | `claim`, whose success must match `ok` |
| `push` | page block took | `push`, which must take the page exactly when `took` is 1 |

## What the replayer adds, and why it is sound

* **Geometry is abstract.** Slices are as large as any page needs, and
  alignment is not checked. Page geometry and pointer arithmetic are a
  separate concern. Each page's own capacity is checked against the
  `reserved` count Rust reports.
* **Block identities are paired at allocation.** Rimalloc puts an owner's
  free straight onto `free` (`UPSTREAM_DIFF.md`); the model puts it on
  `localFree`. So the model's next allocation may pick a different block
  than Rust. Blocks of a page are interchangeable in the model, so the
  replayer pairs the Rust block with the model's block when it is
  allocated, and drops the pair when it is freed. It rejects a Rust
  allocation of a block that is still live and a free of a block that is not.
* **Owner-local steps the model allows at any time are inserted:** a
  `moveLocal` before an allocation that finds the model's `free` empty.
* **The program's hand-off is inserted.** A block freed by a thread other
  than the one that allocated it gets a `handoff` first. The program must
  synchronize when it passes a pointer, and the tests do.
* **A relaxed load's write is searched.** `freeLocal` needs the index of the
  thread-id write the load returned; the replayer tries every write the
  thread may still read.
* **Racing stamps are retried.** If an event is rejected, a later event of
  another thread (within a small window, keeping each thread's order) is
  tried first. This covers events stamped after their operation without a
  step lock. It cannot cover the thread-free word, where a stamp may be late
  by any amount and in either direction, which is why those events are
  stamped in the operation's own step.
-/

namespace Rimalloc.Trace

open Rimalloc.Model Rimalloc.Explore

/-- One line of a trace. -/
structure Ev where
  line : Nat
  seq : Nat
  tid : Nat
  op : String
  args : Array Nat
  deriving Repr, Inhabited

private def hexDigit (c : Char) : Option Nat :=
  if '0' ≤ c ∧ c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c ∧ c ≤ 'f' then some (c.toNat - 'a'.toNat + 10)
  else if 'A' ≤ c ∧ c ≤ 'F' then some (c.toNat - 'A'.toNat + 10)
  else none

def parseNum (s : String) : Option Nat :=
  if s.startsWith "0x" then
    let digits := (s.drop 2).toString.toList
    if digits.isEmpty then none
    else digits.foldlM (fun acc c => (hexDigit c).map (acc * 16 + ·)) 0
  else s.toNat?

def parseLine (line : Nat) (s : String) : Except String (Option Ev) := do
  let s := s.trimAscii.toString
  if s.isEmpty || s.startsWith "#" || s.startsWith "rimalloc-trace" then return none
  let ws := (s.splitOn " ").filter (· ≠ "")
  match ws with
  | seq :: tid :: op :: rest =>
    let some seq := parseNum seq | throw s!"line {line}: bad stamp {seq}"
    let some tid := parseNum tid | throw s!"line {line}: bad thread {tid}"
    let mut args := #[]
    for a in rest do
      let some n := parseNum a | throw s!"line {line}: bad argument {a}"
      args := args.push n
    return some { line, seq, tid, op, args }
  | _ => throw s!"line {line}: expected `<seq> <thread> <op> <args>`"

def arity : String → Option Nat
  | "carena" => some 8
  | "cclaim" | "csetup" | "csched" => some 4
  | "crun" => some 5
  | "cextend" | "crelease" | "cfree" | "cpclaim" | "cpfree" => some 3
  | "lpush" | "lobs" => some 6
  | "lretire" | "lselect" | "ltofull" | "lunfull" | "lremove" => some 4
  | "lteardown" => some 1
  | "init" => some 7
  | "alloc" | "free" | "interior" | "push" => some 3
  | "collect" | "extend" => some 3
  | "claim" | "partly" => some 2
  | "release" | "uninterior" | "movelocal" | "abandon" | "map" | "unmap" | "reclaim"
  | "unown" | "find" | "rearm" => some 1
  | _ => none

/-- Parse a whole trace and check each event's arity. -/
def parse (lines : Array String) : Except String (Array Ev) := do
  let mut out := #[]
  for h : i in [:lines.size] do
    if let some e ← parseLine (i + 1) lines[i] then
      match arity e.op with
      | none => throw s!"line {e.line}: unknown operation `{e.op}`"
      | some n =>
        if e.args.size ≠ n then
          throw s!"line {e.line}: `{e.op}` takes {n} arguments, got {e.args.size}"
      out := out.push e
  return out

/-! ## The instance a trace needs -/

/-- Sizes read off a whole trace before replaying it. -/
structure Shape where
  threads : Nat
  pages : Nat
  blocks : Nat
  /-- Compact slice numbers: every (arena, slice) a page lives on, in order,
  so the slices of one page stay consecutive. -/
  slice : Std.HashMap (Nat × Nat) Nat
  slices : Nat

def shape (evs : Array Ev) : Shape := Id.run do
  let mut threads := 0
  let mut pages := 0
  let mut blocks := 1
  let mut keys : Array (Nat × Nat) := #[]
  for e in evs do
    threads := max threads (e.tid + 1)
    if e.op == "init" then
      pages := pages + 1
      blocks := max blocks e.args[6]!
      for j in [:e.args[3]!] do
        keys := keys.push (e.args[1]!, e.args[2]! + j)
  let sorted := keys.qsort (fun a b => a.1 < b.1 || (a.1 == b.1 && a.2 < b.2))
  let mut slice : Std.HashMap (Nat × Nat) Nat := {}
  let mut n := 0
  for k in sorted do
    if !slice.contains k then
      slice := slice.insert k n
      n := n + 1
  return { threads := max threads 1, pages := max pages 1, blocks, slice, slices := max n 1 }

/-- The explorer instance for a trace: slices big enough for any page, and no
cap on the thread-id word's history. -/
def Shape.inst (sh : Shape) : Inst :=
  { threads := sh.threads, pages := sh.pages, blocks := sh.blocks, slices := sh.slices,
    sliceSize := some (2 ^ 40), xcap := 0 }

/-! ## Keeping replay fast, and what replay checks

The model's state is a record of functions, and every step wraps them in one
more update, so long replays must rebuild the state as array lookups
(`tabulate`). Rebuilding every location's view and message costs as much as
the trace is long, per step. Most of that is not needed:

* The guards of `step` read views and messages only through `XReadable`
  (`freeLocal`), at the thread-id word's write locations (`Loc.xw`) of live
  pages.
* Every update of a view or message in `step` is pointwise in the location
  (`touch`, `xappend`, `xread`, the read-modify-write joins, `handoff`), so the
  entries at those locations evolve on their own.

So `tabulate` keeps those entries exactly and reads every other location as
seen. Every guard then decides exactly as in the model, the trace is a run of
the model, and `reachable_inv` and `reachable_raceFree`
(`Rimalloc.Proofs.Protocol`) give its invariants and race freedom. The replay
therefore checks the guards and Rust's own reports; `step`'s race flag, which
the approximation makes meaningless, is ignored, and the explorer's invariant
check runs every `checkEvery` actions as a check of the replayer itself.
Messages of dead pages, and thread-id writes of dead pages, are never read
again and are dropped (a page not born yet keeps its messages). `--check-normalize` compares every tabulation with the
untabulated state on everything it keeps. -/

instance : Inhabited Page := ⟨Page.empty 0⟩
instance : Inhabited Mode := ⟨.dead⟩
instance : Inhabited Pc := ⟨.idle⟩
instance : Inhabited XWord := ⟨XWord.default⟩

/-- A state as tables over the trace's domain. -/
structure Tab where
  pages : Array Page
  modes : Array Mode
  holders : Array (Option Nat)
  bits : Array Bool
  borns : Array Bool
  areas : Array (Nat × Nat)
  bsizes : Array Nat
  priors : Array (List Nat)
  xhists : Array (List XWord)
  xowns : Array Nat
  boffs : Array Nat
  pregs : Array Nat
  pcs : Array Pc
  anchors : Array (Option Nat)
  users : Array (Option Nat)
  uadjs : Array Nat
  pendings : Array Bool
  owners : Array (Option Nat)
  lastOccs : Array (Option Nat)
  pmaps : Array (Option Nat)
  /-- Where each page's thread-id writes start in the location tables, for
  live pages. -/
  xbase : Array (Option Nat)
  /-- Thread-id write locations kept. -/
  xlen : Nat
  views : Array Bool
  /-- Messages of pages that are live or not born yet, indexed by `liveIdx`. -/
  liveIdx : Array (Option Nat)
  mtf : Array Bool
  mbit : Array Bool
  mslice : Array Bool
  deriving BEq

def tab (i : Inst) (s : State) : Tab := Id.run do
  let P := i.pages
  let T := i.threads
  let B := i.blocks
  let S := i.slices
  let modes := Array.ofFn (n := P) fun p => s.mode p.1
  let xhists := Array.ofFn (n := P) fun p => s.xhist p.1
  let mut xbase : Array (Option Nat) := Array.replicate P none
  let mut xlocs : Array Loc := #[]
  let mut liveIdx : Array (Option Nat) := Array.replicate P none
  let mut live : Array Nat := #[]
  for p in [:P] do
    if modes[p]! != .dead then
      xbase := xbase.set! p (some xlocs.size)
      for k in [:xhists[p]!.length] do
        xlocs := xlocs.push (.xw p k)
    -- A page not born yet keeps its messages: `init` resets `msgTf` but not
    -- `msgBit`, which later bitmap read-modify-writes on the page join.
    if modes[p]! != .dead || !s.born p then
      liveIdx := liveIdx.set! p (some live.size)
      live := live.push p
  let X := xlocs.size
  return {
    pages := Array.ofFn (n := P) fun p => s.page p.1
    modes, xhists
    holders := Array.ofFn (n := P) fun p => s.holder p.1
    bits := Array.ofFn (n := P) fun p => s.bit p.1
    borns := Array.ofFn (n := P) fun p => s.born p.1
    areas := Array.ofFn (n := P) fun p => s.area p.1
    bsizes := Array.ofFn (n := P) fun p => s.bsize p.1
    priors := Array.ofFn (n := P) fun p => s.prior p.1
    xowns := Array.ofFn (n := P) fun p => s.xown p.1
    boffs := Array.ofFn (n := P) fun p => s.boff p.1
    pregs := Array.ofFn (n := P) fun p => s.preg p.1
    pcs := Array.ofFn (n := T) fun t => s.pc t.1
    anchors := Array.ofFn (n := T * P) fun x => s.anchor (x.1 / P) (x.1 % P)
    users := Array.ofFn (n := P * B) fun x => s.user (x.1 / B) (x.1 % B)
    uadjs := Array.ofFn (n := P * B) fun x => s.uadj (x.1 / B) (x.1 % B)
    pendings := Array.ofFn (n := P * B) fun x => s.pending (x.1 / B) (x.1 % B)
    owners := Array.ofFn (n := S) fun j => s.sliceOwner j.1
    lastOccs := Array.ofFn (n := S) fun j => s.lastOcc j.1
    pmaps := Array.ofFn (n := S) fun j => s.pmap j.1
    xbase, xlen := X
    views := Array.ofFn (n := T * X) fun x => s.view (x.1 / X) xlocs[x.1 % X]!
    liveIdx
    mtf := Array.ofFn (n := live.size * X) fun x => s.msgTf live[x.1 / X]! xlocs[x.1 % X]!
    mbit := Array.ofFn (n := live.size * X) fun x => s.msgBit live[x.1 / X]! xlocs[x.1 % X]!
    mslice := Array.ofFn (n := S * X) fun x => s.msgSlice (x.1 / X) xlocs[x.1 % X]! }

/-- The state a table stands for: exact on what `tab` keeps, every other
location read as seen. -/
def Tab.state (i : Inst) (n : Tab) : State :=
  let P := i.pages
  let T := i.threads
  let B := i.blocks
  let S := i.slices
  let X := n.xlen
  -- Computed once here: `idx` runs on every view and message lookup.
  let xlens := n.xhists.map List.length
  let idx (l : Loc) : Option Nat :=
    match l with
    | .xw p k =>
      match n.xbase.getD p none with
      | some b => if k < xlens.getD p 0 then some (b + k) else none
      | none => none
    | _ => none
  let tabd {α : Type} [Inhabited α] (arr : Array α) (m : Nat) (dflt : α) : Nat → α :=
    fun k => if k < m then arr[k]! else dflt
  { page := tabd n.pages P (Page.empty 0)
    mode := tabd n.modes P .dead
    holder := tabd n.holders P none
    bit := tabd n.bits P false
    pc := tabd n.pcs T .idle
    anchor := fun t p => if t < T && p < P then n.anchors[t * P + p]! else none
    user := fun p b => if p < P && b < B then n.users[p * B + b]! else none
    view := fun t l =>
      if t < T then match idx l with | some k => n.views[t * X + k]! | none => true else true
    msgTf := fun p l =>
      match n.liveIdx.getD p none, idx l with
      | some q, some k => n.mtf[q * X + k]!
      | _, _ => true
    msgBit := fun p l =>
      match n.liveIdx.getD p none, idx l with
      | some q, some k => n.mbit[q * X + k]!
      | _, _ => true
    msgSlice := fun j l =>
      if j < S then match idx l with | some k => n.mslice[j * X + k]! | none => true else true
    born := tabd n.borns P false
    area := tabd n.areas P (0, 0)
    bsize := tabd n.bsizes P 0
    sliceOwner := tabd n.owners S none
    lastOcc := tabd n.lastOccs S none
    prior := tabd n.priors P []
    xhist := tabd n.xhists P []
    xown := tabd n.xowns P 0
    boff := tabd n.boffs P 0
    uadj := fun p b => if p < P && b < B then n.uadjs[p * B + b]! else 0
    pending := fun p b => if p < P && b < B then n.pendings[p * B + b]! else false
    pmap := tabd n.pmaps S none
    preg := tabd n.pregs P 0 }

/-- The tables in which two states differ. -/
def Tab.diff (a b : Tab) : List String :=
  (if a.pages == b.pages then [] else ["pages"]) ++
  (if a.modes == b.modes then [] else ["modes"]) ++
  (if a.holders == b.holders then [] else ["holders"]) ++
  (if a.bits == b.bits then [] else ["bits"]) ++
  (if a.borns == b.borns then [] else ["borns"]) ++
  (if a.areas == b.areas then [] else ["areas"]) ++
  (if a.bsizes == b.bsizes then [] else ["bsizes"]) ++
  (if a.priors == b.priors then [] else ["priors"]) ++
  (if a.xhists == b.xhists then [] else ["xhists"]) ++
  (if a.xowns == b.xowns then [] else ["xowns"]) ++
  (if a.boffs == b.boffs then [] else ["boffs"]) ++
  (if a.pregs == b.pregs then [] else ["pregs"]) ++
  (if a.pcs == b.pcs then [] else ["pcs"]) ++
  (if a.anchors == b.anchors then [] else ["anchors"]) ++
  (if a.users == b.users then [] else ["users"]) ++
  (if a.uadjs == b.uadjs then [] else ["uadjs"]) ++
  (if a.pendings == b.pendings then [] else ["pendings"]) ++
  (if a.owners == b.owners then [] else ["owners"]) ++
  (if a.lastOccs == b.lastOccs then [] else ["lastOccs"]) ++
  (if a.pmaps == b.pmaps then [] else ["pmaps"]) ++
  (if a.xbase == b.xbase then [] else ["xbase"]) ++
  (if a.xlen == b.xlen then [] else ["xlen"]) ++
  (if a.views == b.views then [] else ["views"]) ++
  (if a.liveIdx == b.liveIdx then [] else ["liveIdx"]) ++
  (if a.mtf == b.mtf then [] else ["mtf"]) ++
  (if a.mbit == b.mbit then [] else ["mbit"]) ++
  (if a.mslice == b.mslice then [] else ["mslice"]) ++
  []

def tabulate (i : Inst) (s : State) : State := (tab i s).state i

/-- Two states agree on everything replay keeps. -/
def sameOn (i : Inst) (a b : State) : Bool := tab i a == tab i b

/-! ## Replay -/

structure Replay where
  inst : Inst
  plan : InstPlan
  s : State
  /-- The state without tabulation, kept only by `--check-normalize`. -/
  raw : Option State
  /-- Model page id of each live page address. -/
  pageId : Std.HashMap Nat Nat := {}
  nextId : Nat := 0
  /-- Model block of each live Rust block, keyed by (model page, Rust block). -/
  blocks : Std.HashMap (Nat × Nat) Nat := {}
  /-- Rust's capacity and reserved count of each model page. -/
  rcap : Std.HashMap Nat Nat := {}
  rres : Std.HashMap Nat Nat := {}
  /-- Model actions applied, including inserted ones. -/
  acts : Nat := 0

def Replay.cfg (r : Replay) : Cfg := r.inst.cfg

/-- How many actions may wrap the state's functions before it is tabulated
again. -/
def tabulateEvery : Nat := 4

/-- Whether the model's guards allow action `a`. -/
def Replay.allows (r : Replay) (a : Act) : Bool := (step r.cfg mimallocOrders r.s a).isSome

/-- How often the explorer's invariant check runs (a check of the replayer:
the invariants are theorems for every state replay reaches). -/
def checkEvery : Nat := 64

/-- Apply one model action, or say why the model refuses it. -/
def Replay.act (r : Replay) (a : Act) : Except String Replay := do
  match step r.cfg mimallocOrders r.s a with
  | none => throw s!"the model refuses {repr a}"
  | some o =>
    let acts := r.acts + 1
    let s := if acts % tabulateEvery == 0 then tabulate r.inst o.s else o.s
    let raw ← match r.raw with
      | none => pure none
      | some raw =>
        match step r.cfg mimallocOrders raw a with
        | none => throw s!"normalization check: the untabulated state refuses {repr a}"
        | some o' =>
          if !sameOn r.inst o'.s s then
            throw s!"normalization check: tabulating the state changed {repr a} in {(tab r.inst o'.s).diff (tab r.inst s)}"
          pure (some o'.s)
    if acts % checkEvery == 0 then
      if let some msg := violation r.plan s then
        throw s!"after {repr a}: {msg}"
    return { r with s, raw, acts }

def Replay.page (r : Replay) (addr : Nat) : Except String Nat :=
  match r.pageId.get? addr with
  | some p => pure p
  | none => throw s!"page 0x{String.ofList (Nat.toDigits 16 addr)} was never initialized"

def Replay.check (what : String) (rust model : Nat) : Except String Unit :=
  if rust == model then pure () else throw s!"Rust reports {what} {rust}, the model {model}"

/-- The model block paired with a live Rust block. -/
def Replay.block (r : Replay) (p b : Nat) : Except String Nat :=
  match r.blocks.get? (p, b) with
  | some m => pure m
  | none => throw s!"block {b} of page {p} is freed but is not allocated"

/-- Hand a block to thread `t` if another thread allocated it. -/
def Replay.handTo (r : Replay) (t p m : Nat) : Except String Replay :=
  match r.s.user p m with
  | some u => if u == t then pure r else r.act (.handoff u t p m)
  | none => throw s!"block {m} of page {p} has no user"

/-- The pointer offset an `interior` right after `evs[i]` (same thread) gives. -/
def adjustAfter (evs : Array Ev) (i : Nat) : Nat := Id.run do
  let e := evs[i]!
  for j in [i + 1 : evs.size] do
    let f := evs[j]!
    if f.tid == e.tid then
      if f.op == "interior" && f.args[0]! == e.args[0]! && f.args[1]! == e.args[1]! then
        return f.args[2]!
      return 0
  return 0

/-- Replay one event. -/
def Replay.event (r : Replay) (sh : Shape) (evs : Array Ev) (i : Nat) : Except String Replay := do
  let e := evs[i]!
  let t := e.tid
  let a := e.args
  match e.op with
  | "init" =>
    let some st := sh.slice.get? (a[1]!, a[2]!) | throw "init: slice not in the trace's shape"
    let p := r.nextId
    let r ← ({ r with nextId := p + 1 } : Replay).act (.init t p st a[3]! a[4]! a[5]!)
    if a[6]! > r.inst.blocks then throw "init: more blocks than the instance has"
    return { r with pageId := r.pageId.insert a[0]! p, rcap := r.rcap.insert p 0,
                    rres := r.rres.insert p a[6]! }
  | "release" =>
    let p ← r.page a[0]!
    let r ← r.act (.release t p)
    return { r with pageId := r.pageId.erase a[0]! }
  | "alloc" =>
    let p ← r.page a[0]!
    if a[1]! ≥ r.rcap.getD p 0 then throw s!"alloc: block {a[1]!} is beyond the page's capacity"
    if r.blocks.contains (p, a[1]!) then
      throw s!"alloc: Rust hands out block {a[1]!} of page {p}, which is still allocated"
    let r ← if (r.s.page p).free.isEmpty && r.s.holder p == some t then r.act (.moveLocal t p)
      else pure r
    let some m := (r.s.page p).free.head? | throw "alloc: the model's page has no free block"
    let r ← r.act (.alloc t p 0 1 (adjustAfter evs i))
    Replay.check "used" a[2]! (r.s.page p).used
    return { r with blocks := r.blocks.insert (p, a[1]!) m }
  | "interior" =>
    let p ← r.page a[0]!
    let m ← r.block p a[1]!
    r.act (.markInterior t p m)
  | "uninterior" =>
    let p ← r.page a[0]!
    r.act (.clearInterior t p)
  | "free" =>
    let p ← r.page a[0]!
    let m ← r.block p a[1]!
    let r ← r.handTo t p m
    let n := (r.s.xhist p).length
    let some k := (List.range n).reverse.find? (fun k => r.allows (.freeLocal t p m k))
      | throw s!"free: no thread-id write thread {t} may read names it as the owner of page {p}"
    let r ← r.act (.freeLocal t p m k)
    Replay.check "used" a[2]! (r.s.page p).used
    return { r with blocks := r.blocks.erase (p, a[1]!) }
  | "collect" =>
    let p ← r.page a[0]!
    Replay.check "collected blocks" a[1]! (r.s.page p).tf.length
    let r ← r.act (.collect t p)
    Replay.check "used" a[2]! (r.s.page p).used
    return r
  | "partly" =>
    let p ← r.page a[0]!
    let r ← r.act (.collectPartly t p)
    Replay.check "used" a[1]! (r.s.page p).used
    return r
  | "movelocal" => r.act (.moveLocal t (← r.page a[0]!))
  | "extend" =>
    let p ← r.page a[0]!
    if a[2]! > r.rres.getD p 0 then throw s!"extend: capacity {a[2]!} beyond the page's reserved blocks"
    let r ← r.act (.extend t p a[1]!)
    Replay.check "capacity" a[2]! (r.s.page p).capacity
    return { r with rcap := r.rcap.insert p a[2]! }
  | "abandon" => r.act (.abandon t (← r.page a[0]!))
  | "map" => r.act (.map t (← r.page a[0]!))
  | "unmap" => r.act (.unmap t (← r.page a[0]!))
  | "reclaim" => r.act (.reclaim t (← r.page a[0]!))
  | "unown" => r.act (.unown t (← r.page a[0]!))
  | "find" => r.act (.find t (← r.page a[0]!))
  | "rearm" => r.act (.rearm t (← r.page a[0]!))
  | "claim" =>
    let p ← r.page a[0]!
    Replay.check "claim success" a[1]! (if (r.s.holder p).isNone then 1 else 0)
    r.act (.claim t p)
  | "push" =>
    let p ← r.page a[0]!
    let m ← r.block p a[1]!
    let r ← r.handTo t p m
    Replay.check "push took the page" a[2]! (if (r.s.holder p).isNone then 1 else 0)
    let r ← r.act (.push t p m)
    return { r with blocks := r.blocks.erase (p, a[1]!) }
  | op => throw s!"unknown operation `{op}`"

/-- How far ahead a racing stamp may be reordered. -/
def window : Nat := 8

def showEv (e : Ev) : String :=
  s!"line {e.line}: {e.seq} {e.tid} {e.op} {e.args.toList}"

/-- Whether an event belongs to the commit model (`Rimalloc.CommitTrace`). -/
def isCommitOp (op : String) : Bool :=
  op ∈ ["carena", "cclaim", "crun", "csetup", "cextend", "crelease", "csched", "cfree",
        "cpclaim", "cpfree"]

/-- Whether an event belongs to the queue model (`Rimalloc.LifecycleTrace`). -/
def isLifecycleOp (op : String) : Bool :=
  op ∈ ["lpush", "lselect", "ltofull", "lunfull", "lremove", "lretire", "lteardown", "lobs"]

/-- Replay a whole trace's page-protocol events. On success, the number of
model actions taken. -/
def replay (evs : Array Ev) (checkNormalize : Bool) : Except String Nat := do
  let evs := evs.filter fun e => !isCommitOp e.op && !isLifecycleOp e.op
  let sh := shape evs
  let inst := sh.inst
  let init := tabulate inst State.init
  let mut r : Replay := { inst, plan := inst.plan, s := init,
                          raw := if checkNormalize then some State.init else none }
  let mut evs := evs
  let mut i := 0
  while i < evs.size do
    match r.event sh evs i with
    | .ok r' =>
      r := r'
      i := i + 1
    | .error msg =>
      -- A later event of another thread may belong before this one.
      let mut fixed := false
      let mut seen : List Nat := [evs[i]!.tid]
      for j in [i + 1 : min evs.size (i + 1 + window)] do
        if !fixed then
          let ej := evs[j]!
          if !seen.contains ej.tid then
            let moved := (evs.eraseIdx! j).insertIdx! i ej
            if let .ok r1 := r.event sh moved i then
              if let .ok r2 := r1.event sh moved (i + 1) then
                evs := moved
                r := r2
                i := i + 2
                fixed := true
          seen := ej.tid :: seen
      if !fixed then
        let ctx := (evs.extract (i - min i 8) i).toList.map showEv
        throw s!"{showEv evs[i]!}\n  {msg}\n  preceding events:\n    {String.intercalate "\n    " ctx}"
  if let some msg := violation r.plan r.s then throw s!"at the end of the trace: {msg}"
  return r.acts

end Rimalloc.Trace
