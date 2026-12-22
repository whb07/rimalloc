import Rimalloc.Model.Protocol

/-!
# A thread heap's page queues (L1.5)

The page model (`Model/Page.lean`) and the protocol (`Model/Protocol.lean`)
treat a page owned by a heap as one mode. Inside the heap, rimalloc keeps the
page in one of the heap's queues (`core/src/allocator/page/queues.rs`): its own
size class's queue, the huge queue, or the full queue. Each page has an
in-full flag, and a retire countdown (`retire_expire`). The heap also has a
direct cache naming the first page of each small size class's queue
(`fill_direct_pages`). This model is those structures and the operations that
move a page between them, each built from the same primitives as the Rust:
`unlink_node`, `push_back_node`, `push_front_node`, and a direct-cache sync
exactly when the Rust syncs (when a queue's first page changed).

Queues are numbered `1 .. bins` (size classes), `bins + 1` (huge) and
`bins + 2` (full). A page's *home* is its size class's queue, or the huge
queue, fixed by its block size while the heap owns it.
-/

namespace Rimalloc.Model.Lifecycle

open Rimalloc.Model (upd)

structure Cfg where
  bins : Nat
  /-- Size classes whose block size is at most `SMALL_SIZE_MAX`: their first
  page is published in the direct cache. -/
  small : Nat → Bool

namespace Cfg
def huge (c : Cfg) : Nat := c.bins + 1
def full (c : Cfg) : Nat := c.bins + 2
/-- Queues `sync_direct_cache` publishes: small size classes. -/
def direct (c : Cfg) (q : Nat) : Bool := c.small q && decide (1 ≤ q) && decide (q ≤ c.bins)
end Cfg

/-- Whether the heap owns a page: `out` (not this heap's: never allocated,
destroyed, or owned elsewhere), `owned`, or `abandoned` by this heap. -/
inductive Mode | out | owned | abandoned
  deriving DecidableEq, Repr, Hashable

structure State where
  mode : Nat → Mode
  /-- The page's own queue (from its block size). -/
  home : Nat → Nat
  /-- The queue an owned page is in (0: none). -/
  loc : Nat → Nat
  inFull : Nat → Bool
  /-- `retire_expire`; 0 is "not retired". -/
  retire : Nat → Nat
  queues : Nat → List Nat
  /-- Direct-cache entry of a small size class (`none`: the empty page). -/
  direct : Nat → Option Nat

def State.init : State :=
  { mode := fun _ => .out, home := fun _ => 0, loc := fun _ => 0, inFull := fun _ => false,
    retire := fun _ => 0, queues := fun _ => [], direct := fun _ => none }

/-! ## Primitives (`PageQueuePtr` in `queues.rs`) -/

/-- `sync_direct_cache`: publish queue `q`'s first page, if `q` is a small
size class. -/
def State.sync (c : Cfg) (s : State) (q : Nat) : State :=
  if c.direct q then { s with direct := upd s.direct q (s.queues q).head? } else s

/-- `unlink_node`, and the caller's sync when it reports the first page
changed. -/
def State.unlink (c : Cfg) (s : State) (q p : Nat) : State :=
  let s' := { s with queues := upd s.queues q ((s.queues q).erase p) }
  if (s.queues q).head? = some p then s'.sync c q else s'

/-- `push_back_node`, and the caller's sync when it reports the first page
changed (the queue was empty). -/
def State.pushBack (c : Cfg) (s : State) (q p : Nat) : State :=
  let s' := { s with queues := upd s.queues q (s.queues q ++ [p]) }
  if s.queues q = [] then s'.sync c q else s'

/-- `push_front_node`, then a sync (`push_page_internal`, `move_to_front`). -/
def State.pushFront (c : Cfg) (s : State) (q p : Nat) : State :=
  ({ s with queues := upd s.queues q (p :: s.queues q) } : State).sync c q

/-- `enqueue_from`: unlink from `src`, push to the back of `dst`. The
in-full flag is the caller's to set. -/
def State.move (c : Cfg) (s : State) (src dst p : Nat) : State :=
  (s.unlink c src p).pushBack c dst p

/-! ## Operations -/

inductive Act
  /-- `alloc_fresh_page_for_queue`: a fresh page joins the front of queue `q`. -/
  | fresh (p q : Nat)
  /-- `OwnedAbandonedPage::reclaim_for`: joins the back of queue `q`. -/
  | reclaim (p q : Nat)
  /-- `find_free_page`: `move_to_front`, then `reset_retire_expire`. -/
  | select (p : Nat)
  /-- `move_to_full_queue` (no abandon): `QueuedPage::into_full`. -/
  | toFull (p : Nat)
  /-- `move_from_full_queue`: `QueuedPage::unfull`. -/
  | unfull (p : Nat)
  /-- `free_from_normal`, `free_from_full`, an all-free abandon: `remove`,
  then the page is released. -/
  | destroy (p : Nat)
  /-- `LocalClass::abandon` of a page with live blocks: `remove`. -/
  | abandon (p : Nat)
  /-- `AllFreePage::retire` of the only page of a size class: countdown `n`. -/
  | retire (p n : Nat)
  /-- `reset_retire_expire`. -/
  | unretire (p : Nat)
  /-- `decrement_retire_expire` that leaves it positive. -/
  | tick (p : Nat)
  /-- `detach_pages_for_teardown` (`heap::destroy`). -/
  | teardown
  deriving Repr, DecidableEq

/-- The page an operation acts on (`teardown` acts on all). -/
def Act.page : Act → Option Nat
  | .fresh p _ | .reclaim p _ | .select p | .toFull p | .unfull p | .destroy p | .abandon p
  | .retire p _ | .unretire p | .tick p => some p
  | .teardown => none

/-- Make `p` owned in queue `q` with in-full flag `f`. -/
def State.place (s : State) (p q : Nat) (f : Bool) : State :=
  { s with mode := upd s.mode p .owned, loc := upd s.loc p q, inFull := upd s.inFull p f }

/-- Take `p` out of its queue and the heap, leaving it in mode `m`. -/
def State.leave (c : Cfg) (s : State) (p : Nat) (m : Mode) : State :=
  { s.unlink c (s.loc p) p with
    mode := upd s.mode p m, loc := upd s.loc p 0, inFull := upd s.inFull p false }

def step (c : Cfg) (s : State) : Act → Option State
  | .fresh p q =>
    if s.mode p = .out ∧ 1 ≤ q ∧ q ≤ c.huge then
      some ((({ s with home := upd s.home p q, retire := upd s.retire p 0 } : State).place p q false).pushFront c q p)
    else none
  | .reclaim p q =>
    if s.mode p ≠ .owned ∧ 1 ≤ q ∧ q ≤ c.huge then
      some ((({ s with home := upd s.home p q } : State).place p q false).pushBack c q p)
    else none
  | .select p =>
    if s.mode p = .owned ∧ s.loc p = s.home p then
      let q := s.home p
      let s' : State := { s with retire := upd s.retire p 0 }
      some (if (s.queues q).head? = some p then s' else (s'.unlink c q p).pushFront c q p)
    else none
  | .toFull p =>
    if s.mode p = .owned ∧ s.loc p = s.home p then
      some ((s.move c (s.home p) c.full p).place p c.full true)
    else none
  | .unfull p =>
    if s.mode p = .owned ∧ s.loc p = c.full then
      some ((s.move c c.full (s.home p) p).place p (s.home p) false)
    else none
  | .destroy p => if s.mode p = .owned then some (s.leave c p .out) else none
  | .abandon p => if s.mode p = .owned then some (s.leave c p .abandoned) else none
  | .retire p n =>
    if s.mode p = .owned ∧ s.loc p = s.home p ∧ s.home p ≤ c.bins ∧ s.queues (s.home p) = [p] ∧
        s.retire p = 0 ∧ 0 < n then
      some { s with retire := upd s.retire p n }
    else none
  | .unretire p => if s.mode p = .owned then some { s with retire := upd s.retire p 0 } else none
  | .tick p =>
    if s.mode p = .owned ∧ 1 < s.retire p then some { s with retire := upd s.retire p (s.retire p - 1) }
    else none
  | .teardown =>
    some { s with
      mode := fun p => if s.mode p = .owned then .out else s.mode p
      loc := fun _ => 0, inFull := fun _ => false, queues := fun _ => [], direct := fun _ => none }

end Rimalloc.Model.Lifecycle
