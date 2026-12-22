import Rimalloc.Model.Protocol

/-!
# L3c: a bitmap chunk and its chunkmap bit

`Model.Arena` treats each bit of a bitmap on its own. The real bitmap
(`core/src/internal/bitmap.rs`, `bitmap/bfield.rs`, `bitmap/chunkmap.rs`) packs
bits into 64-bit words, claims a range across two words by clearing them one
at a time (rolling the first back if the second is taken), and keeps a
chunkmap: one bit per chunk saying it may hold set bits, which every search
uses to skip empty chunks.

The chunkmap is only a hint, so it cannot make two claims succeed on one bit.
What it can do is hide a set bit: if its bit is clear while the chunk has a
set bit, no search finds that bit again. Its protocol prevents that:

* a free sets its bit in the chunk word, then the chunkmap bit;
* the empty check reads the chunk's words, and if they are all clear, clears
  the chunkmap bit (a read-modify-write), reads the words again, and sets the
  chunkmap bit back if anything reappeared;
* a claim that rolls back marks the chunk non-empty afterwards.

The re-read is a relaxed load, so it may read an old value. What makes it see
a free that raced with it is synchronization through the chunkmap word: every
chunkmap operation is an `AcqRel` read-modify-write, so the chunkmap word's
message carries the view of every thread that wrote it.

The model has the chunk's `nw` words of `bits` bits with their full
modification orders (newest first; a relaxed load may read any write the
thread does not know to be overwritten), the chunkmap bit's value and
message, and views. Chunk word operations are read-modify-writes that give
their thread its own write but, unlike rimalloc's (`AcqRel`), synchronize
nothing else: with less synchronization there are more behaviours, so what
holds here holds for the code.
-/

namespace Rimalloc.Model.Bitmap

open Rimalloc.Model (upd upd_same upd_ne upd_apply)

abbrev Agent := Nat
/-- A word's value: which bits are set. -/
abbrev Val := Nat → Bool

/-- What a view knows: for each chunk word, how far into its modification
order (0 is the word's first value). -/
abbrev View := Nat → Nat

def View.join (v w : View) : View := fun i => max (v i) (w i)

/-- The size of a chunk. -/
structure Cfg where
  /-- Words in the chunk. -/
  nw : Nat
  /-- Bits per word. -/
  bits : Nat

/-- Where an agent is. -/
inductive Pc
  | idle
  /-- A free of bit `b` of word `w`: the bit is set, the chunkmap is next. -/
  | freeing (w b : Nat)
  /-- The empty check reading word `k` the first time; `seen`: a word read
  so far held a set bit. -/
  | check1 (k : Nat) (seen : Bool)
  /-- It read every word clear and will clear the chunkmap bit. -/
  | clearing
  /-- It cleared the chunkmap bit and re-reads word `k`. -/
  | check2 (k : Nat) (seen : Bool)
  /-- It saw a set bit on the re-read and sets the chunkmap bit back. -/
  | recheck
  /-- A claim of the bits `m1` of word `w1` and `m2` of word `w1 + 1`, with
  `m1` cleared, about to clear `m2`. -/
  | claiming (w1 : Nat) (m1 m2 : Val)
  /-- It found `m2` taken, set `m1` back, and marks the chunk non-empty. -/
  | remark
  deriving Inhabited

def Pc.isIdle : Pc → Bool
  | .idle => true
  | _ => false

structure State where
  /-- Every value each chunk word has had, newest first: the word's
  modification order, reversed. -/
  hist : Nat → List Val
  /-- The chunkmap bit's value. -/
  cm : Bool
  /-- What the chunkmap word's latest write publishes. -/
  msg : View
  /-- What each agent has seen of each word. -/
  view : Agent → View
  pc : Agent → Pc
  /-- Ghost: who has claimed each bit. -/
  owner : Nat → Nat → Option Agent

/-- A word's latest value. -/
def State.val (s : State) (w : Nat) : Val := (s.hist w).headD fun _ => false

/-- How many writes word `w` has had. -/
def State.len (s : State) (w : Nat) : Nat := (s.hist w).length

/-- Write number `j` (from the oldest) of word `w`. -/
def State.at (s : State) (w j : Nat) : Val := (s.hist w).getD (s.len w - 1 - j) fun _ => false

/-- How many of the newest writes have bit `b` set. -/
def runLen (b : Nat) : List Val → Nat
  | [] => 0
  | v :: vs => if v b then runLen b vs + 1 else 0

/-- Where bit `b` of word `w` was last set: the first write from which it
stays set to the newest. -/
def State.lastSet (s : State) (w b : Nat) : Nat := s.len w - runLen b (s.hist w)

/-- Restrict a mask to the chunk's bits. -/
def Val.inChunk (c : Cfg) (m : Val) : Val := fun b => m b && decide (b < c.bits)

/-- A chunk whose words' initial values are `v0` (within the chunk), its
chunkmap bit set (as after `init_set_range`, which marks a range's chunks
before setting it), with bits held as `owner` says. -/
def State.init (c : Cfg) (v0 : Nat → Val) (owner : Nat → Nat → Option Agent) : State where
  hist := fun w => [fun b => decide (w < c.nw) && Val.inChunk c (v0 w) b]
  cm := true
  msg := fun _ => 0
  view := fun _ _ => 0
  pc := fun _ => .idle
  owner := owner

/-- A read-modify-write of word `w` by `a`: append `f` of the latest value;
`a` has seen its own write. -/
def State.rmw (s : State) (a : Agent) (w : Nat) (f : Val → Val) : State :=
  { s with hist := upd s.hist w (f (s.val w) :: s.hist w),
           view := upd s.view a (upd (s.view a) w (s.len w)) }

/-- A read-modify-write of the chunkmap word by `a`, `AcqRel`: `a` gains what
the word publishes, and the word publishes what `a` has seen. -/
def State.cmRmw (s : State) (a : Agent) (v : Bool) : State :=
  let va := (s.view a).join s.msg
  { s with cm := v, msg := va, view := upd s.view a va }

/-- Some bit of the chunk is set in `v`. -/
def Val.any (c : Cfg) (v : Val) : Bool := (List.range c.bits).any v

/-- Every bit of `m` (within the chunk) is set in `v`. -/
def Val.covers (c : Cfg) (v m : Val) : Bool := (List.range c.bits).all fun b => !m b || v b

inductive Act
  /-- Agent `a` frees bit `b` of word `w`, which it holds (`set_bit`). -/
  | free (a w b : Nat)
  /-- It sets the chunkmap bit (`mark_chunk_nonempty`). -/
  | freeMark (a : Agent)
  /-- Agent `a` starts the empty check (`try_mark_chunk_empty`). -/
  | check (a : Agent)
  /-- It reads the next word, getting write `j` (a relaxed load: any write it
  does not know to be overwritten). -/
  | read (a j : Nat)
  /-- It clears the chunkmap bit after reading every word clear. -/
  | clearMark (a : Agent)
  /-- It sets the chunkmap bit back after re-reading a set bit. -/
  | restore (a : Agent)
  /-- Agent `a` clears the bits `m1` of word `w1`, all set (the first word
  of `try_clear_up_to_field`'s two-word claim). -/
  | claim1 (a w1 : Nat) (m1 m2 : Val)
  /-- It clears `m2` of the next word if all set, and holds both; otherwise
  it sets `m1` back. -/
  | claim2 (a : Agent)
  /-- After a roll-back, it marks the chunk non-empty (`try_clear_in_chunk`'s
  `RolledBack` arm). -/
  | remark (a : Agent)
  deriving Inhabited

/-- The agent taking a step. -/
def Act.agent : Act → Agent
  | .free a _ _ | .freeMark a | .check a | .read a _ | .clearMark a | .restore a
  | .claim1 a _ _ _ | .claim2 a | .remark a => a

/-- Read write `j` of word `k`, as the empty check does at position `k`. -/
def readWord (c : Cfg) (s : State) (a k j : Nat) (seen : Bool) : Option (State × Bool) :=
  if k < c.nw ∧ s.view a k ≤ j ∧ j < s.len k then
    some ({ s with view := upd s.view a (upd (s.view a) k j) }, seen || Val.any c (s.at k j))
  else none

def step (c : Cfg) (s : State) : Act → Option State
  | .free a w b =>
    if (s.pc a).isIdle && s.owner w b == some a && decide (w < c.nw) && decide (b < c.bits) then
      let s := s.rmw a w (fun v => upd v b true)
      some { s with pc := upd s.pc a (.freeing w b), owner := upd s.owner w (upd (s.owner w) b none) }
    else none
  | .freeMark a =>
    match s.pc a with
    | .freeing _ _ => some { s.cmRmw a true with pc := upd s.pc a .idle }
    | _ => none
  | .check a =>
    if (s.pc a).isIdle && decide (0 < c.nw) then some { s with pc := upd s.pc a (.check1 0 false) }
    else none
  | .read a j =>
    match s.pc a with
    | .check1 k seen =>
      (readWord c s a k j seen).map fun (s', seen') =>
        let pc' : Pc := if k + 1 = c.nw then (if seen' then .idle else .clearing)
                        else .check1 (k + 1) seen'
        { s' with pc := upd s.pc a pc' }
    | .check2 k seen =>
      (readWord c s a k j seen).map fun (s', seen') =>
        let pc' : Pc := if k + 1 = c.nw then (if seen' then .recheck else .idle)
                        else .check2 (k + 1) seen'
        { s' with pc := upd s.pc a pc' }
    | _ => none
  | .clearMark a =>
    match s.pc a with
    | .clearing => some { s.cmRmw a false with pc := upd s.pc a (.check2 0 false) }
    | _ => none
  | .restore a =>
    match s.pc a with
    | .recheck => some { s.cmRmw a true with pc := upd s.pc a .idle }
    | _ => none
  | .claim1 a w1 m1 m2 =>
    let m1 := Val.inChunk c m1
    let m2 := Val.inChunk c m2
    if (s.pc a).isIdle && decide (w1 + 1 < c.nw) && Val.covers c (s.val w1) m1 then
      let s := s.rmw a w1 (fun v b => v b && !m1 b)
      some { s with pc := upd s.pc a (.claiming w1 m1 m2),
                    owner := upd s.owner w1 (fun b => if m1 b then some a else s.owner w1 b) }
    else none
  | .claim2 a =>
    match s.pc a with
    | .claiming w1 m1 m2 =>
      let w2 := w1 + 1
      if Val.covers c (s.val w2) m2 then
        let s := s.rmw a w2 (fun v b => v b && !m2 b)
        some { s with pc := upd s.pc a .idle,
                      owner := upd s.owner w2 (fun b => if m2 b then some a else s.owner w2 b) }
      else
        let s := s.rmw a w1 (fun v b => v b || m1 b)
        some { s with pc := upd s.pc a .remark,
                      owner := upd s.owner w1 (fun b => if m1 b then none else s.owner w1 b) }
    | _ => none
  | .remark a =>
    match s.pc a with
    | .remark => some { s.cmRmw a true with pc := upd s.pc a .idle }
    | _ => none

end Rimalloc.Model.Bitmap
