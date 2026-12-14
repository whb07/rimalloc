import Rimalloc.Model.Protocol

/-!
# L3: arena slices

An arena hands out runs of slices. A slice is free when its bit in
`slices_free` is set. Claiming `count` slices
(`mi_bbitmap_try_find_and_clearN`) clears their bits *one field at a time*
and, if a later field is already taken, sets the cleared bits again
(`mi_bchunk_try_clearN`, `src/bitmap.c`). Claiming is therefore not one
atomic step, and the model clears and rolls back one slice per step, which
covers any split into fields. Freeing (`mi_bbitmap_setN`) sets the bits
again, one per step.

The same claim serves two purposes:

* `use`: a page or an OS-sized block (`mi_arena_try_alloc_at`);
* `purge`: `mi_arena_try_purge_range` claims free slices so that no one can
  allocate them while it decommits them, then frees them again.

The owner of a slice may commit or decommit it (`slices_committed`, by the
allocating thread in `mi_arena_try_alloc_at`, by the purger in
`mi_arena_purge`). `owner` is ghost state: the C code does not record who
cleared a bit.

Who may *see* the memory of a claimed range is the publication question
answered for pages in `Rimalloc.Model.Protocol` (`Site.pageFree`,
`Site.pageAlloc`); this model is about exclusive ownership of slices.
-/

namespace Rimalloc.Model.Arena

/-- Whoever claims slices: a thread allocating a page, or a purge. An agent
holds at most one range; a thread holding many ranges is many agents. -/
abbrev Agent := Nat

inductive Purpose
  | use
  | purge
  deriving DecidableEq, Repr

inductive Pc
  | idle
  /-- Claiming `count` slices from `start`; the first `done` are cleared. -/
  | claiming (start count done : Nat) (purpose : Purpose)
  /-- A claim failed; the first `left` slices are still to be set again. -/
  | rollback (start left : Nat)
  /-- Holds slices `start .. start + count - 1`. -/
  | owns (start count : Nat) (purpose : Purpose)
  /-- Giving the range back; the first `done` slices are free again. -/
  | freeing (start count done : Nat)
  deriving DecidableEq, Repr

structure State where
  free : Nat → Bool
  committed : Nat → Bool
  owner : Nat → Option Agent
  pc : Agent → Pc

/-- A fresh arena: every slice free, committed or not. -/
def State.init (committed : Nat → Bool) : State :=
  { free := fun _ => true, committed, owner := fun _ => none, pc := fun _ => .idle }

inductive Act
  /-- Start claiming `count > 0` slices from `start`. -/
  | start (a start count : Nat) (purpose : Purpose)
  /-- Clear the next slice's bit if it is free, else start rolling back. -/
  | claimNext (a : Agent)
  /-- Set one bit of a failed claim again. -/
  | rollbackNext (a : Agent)
  /-- The owner commits (`true`) or decommits (`false`) slice `i`. -/
  | commit (a : Agent) (i : Nat) (v : Bool)
  /-- Start giving the range back. -/
  | release (a : Agent)
  /-- Set the next bit of the range being given back. -/
  | freeNext (a : Agent)

def step (s : State) : Act → Option State
  | .start a st n pu =>
    if s.pc a = .idle ∧ 0 < n then some { s with pc := upd s.pc a (.claiming st n 0 pu) } else none
  | .claimNext a =>
    match s.pc a with
    | .claiming st n k pu =>
      if s.free (st + k) then
        some { s with
          free := upd s.free (st + k) false
          owner := upd s.owner (st + k) (some a)
          pc := upd s.pc a (if k + 1 = n then .owns st n pu else .claiming st n (k + 1) pu) }
      else some { s with pc := upd s.pc a (.rollback st k) }
    | _ => none
  | .rollbackNext a =>
    match s.pc a with
    | .rollback st (k + 1) =>
      some { s with
        free := upd s.free (st + k) true
        owner := upd s.owner (st + k) none
        pc := upd s.pc a (.rollback st k) }
    | .rollback _ 0 => some { s with pc := upd s.pc a .idle }
    | _ => none
  | .commit a i v =>
    match s.pc a with
    | .owns st n _ =>
      if st ≤ i ∧ i < st + n then some { s with committed := upd s.committed i v } else none
    | _ => none
  | .release a =>
    match s.pc a with
    | .owns st n _ => some { s with pc := upd s.pc a (.freeing st n 0) }
    | _ => none
  | .freeNext a =>
    match s.pc a with
    | .freeing st n k =>
      if k < n then
        some { s with
          free := upd s.free (st + k) true
          owner := upd s.owner (st + k) none
          pc := upd s.pc a (if k + 1 = n then .idle else .freeing st n (k + 1)) }
      else none
    | _ => none

/-- The slices an agent's state accounts for. -/
def Covers : Pc → Nat → Prop
  | .idle, _ => False
  | .claiming st _ k _, i => st ≤ i ∧ i < st + k
  | .rollback st k, i => st ≤ i ∧ i < st + k
  | .owns st n _, i => st ≤ i ∧ i < st + n
  | .freeing st n k, i => st + k ≤ i ∧ i < st + n

/-- The slice invariant: a bit is clear exactly when some agent has cleared
it, and that agent's state accounts for it. -/
structure Inv (s : State) : Prop where
  free_iff : ∀ i, s.free i = true ↔ s.owner i = none
  owner_covers : ∀ i a, s.owner i = some a → Covers (s.pc a) i
  covers_owner : ∀ a i, Covers (s.pc a) i → s.owner i = some a
  claiming_lt : ∀ a st n k pu, s.pc a = .claiming st n k pu → k < n
  freeing_lt : ∀ a st n k, s.pc a = .freeing st n k → k < n
  owns_pos : ∀ a st n pu, s.pc a = .owns st n pu → 0 < n

/-- The agent taking a step. -/
def Act.agent : Act → Agent
  | .start a _ _ _ | .claimNext a | .rollbackNext a | .commit a _ _ | .release a | .freeNext a => a

end Rimalloc.Model.Arena
