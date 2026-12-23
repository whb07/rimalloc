import Rimalloc.Model.Protocol

/-!
# L3b: commit, decommit, purge and their accounting

An arena's slices are memory that may or may not be committed by the OS.
Four bitmaps describe them (`core/src/allocator/arena.rs`, `arena/purge.rs`):

* `slices_free`: free in the arena (`Model.Arena`; here `owner = none`);
* `slices_committed`: known committed;
* `slices_dirty`: may hold non-zero bytes (never cleared);
* `slices_purge`: a purge is wanted (a hint, not protected by ownership).

The OS side is ghost state: whether a slice is accessible, and whether its
bytes are all zero. `stat` is `stats.committed`, in slices, exactly as the
code adjusts it.

Claims of a range are atomic, as `Model.Arena` shows the bit-by-bit claim
implements (`Proofs/Slices.lean`). Everything a claimer then does to its range
is a step on one slice, in the order the code does it; a step that the code
does to a run of slices is that many steps, which only the owner can observe.

Agents:

* a page allocation (`ArenaPtr::try_alloc_at`, then `alloc_fresh_page`,
  `extend_page_free` and finally `AllFreePage::release_to_arena`);
* a purger (`try_purge`: drain the purge bits, claim, decommit, free).

Not modelled: purge deadlines (they decide when, not what), the platform's
reset (`MADV_FREE` keeps memory accessible and its bytes as they are, which
is a no-op here), and page geometry within a slice (`PAGE_MIN_COMMIT_SIZE` is
one slice, so a page commits whole slices).
-/

namespace Rimalloc.Model.Commit

open Rimalloc.Model (upd upd_same upd_ne upd_apply)

abbrev Agent := Nat

/-- How the arena was created (`reserve_os_arena`, `init_arena`) and what
the host does. -/
structure Cfg where
  /-- Slices after the arena's info slices. -/
  slices : Nat
  /-- `os::has_overcommit()`: committed memory is charged when first used. -/
  overcommit : Bool
  /-- Large OS pages: never decommitted, never purged. -/
  pinned : Bool
  /-- The OS gave the arena zeroed memory (`initially_zero`). -/
  initZero : Bool
  /-- The arena was committed when reserved (`initially_committed`). -/
  eager : Bool
  /-- Purges decommit (`purge_decommits`); otherwise they reset. -/
  purgeDecommits : Bool
  deriving DecidableEq, Repr

/-- Where an agent is. -/
inductive Pc
  | idle
  /-- Holds `st .. st+n-1` after an atomic claim, setting it up for a page;
  `k` slices are done. `cmt`: the page asked for committed memory. `partly`:
  the page did not, and the range was partly committed at the claim, so its
  committed slices are decommitted. `kept`: such a decommit left memory
  committed, so the rest must be committed (`commit_uncommitted_runs`). `iz`:
  the range was never dirty in a zeroed arena (`initially_zero`). `fresh`:
  nothing was committed at the claim and every commit so far reported zero
  (the `commit_zero` override). -/
  | setup (st n : Nat) (cmt partly kept iz fresh : Bool) (k : Nat)
  /-- A page on `st .. st+n-1`. `sc` is `slice_committed`: `none` when the
  range was all committed at setup, `some b` when only the first `b` slices
  are committed, on demand. -/
  | page (st n : Nat) (sc : Option Nat)
  /-- Giving the range back (`release_to_arena`): `k` slices reconciled. -/
  | releasing (st n : Nat) (sc : Option Nat) (k : Nat)
  /-- Scheduling the purge of the range (`schedule_purge`): `k` slices done. -/
  | scheduling (st n k : Nat)
  /-- A purger drained the purge bits of `st .. st+n-1` and will try to claim it. -/
  | drained (st n : Nat)
  /-- A purger holds `st .. st+n-1`; `k` slices purged. -/
  | purging (st n k : Nat)
  deriving DecidableEq, Repr, Hashable

structure State where
  owner : Nat → Option Agent
  committed : Nat → Bool
  dirty : Nat → Bool
  purgeReq : Nat → Bool
  /-- Ghost: the OS has the slice committed. -/
  acc : Nat → Bool
  /-- Ghost: every byte of the slice is zero. -/
  zero : Nat → Bool
  pc : Agent → Pc
  /-- `stats.committed`, in slices. -/
  stat : Int

/-- `os::charged_on_first_use`: are committed slices charged when first used,
not when the arena is reserved? Only an arena that starts zeroed keeps the
dirty bits that tell a first use from a reuse. (Rust also asks whether the
arena starts committed; in one that does not, a committed slice is dirty.) -/
def Cfg.firstUse (c : Cfg) : Bool := c.overcommit && !c.pinned && c.initZero

/-- The arena right after `reserve_os_arena` and `init_arena`: every slice
free; committed and accessible when reserved committed (pinned memory always
is); dirty unless the OS zeroed it. The accounting: `os::alloc_aligned`
charges a committed arena; `reserve_os_arena` takes that charge back up front
for one that is charged on first use (`Cfg.firstUse`). -/
def State.init (c : Cfg) : State :=
  let cm := c.eager || c.pinned
  { owner := fun _ => none
    committed := fun _ => cm
    dirty := fun _ => !c.initZero
    purgeReq := fun _ => false
    acc := fun _ => cm
    zero := fun _ => c.initZero
    pc := fun _ => .idle
    stat := if cm && !c.firstUse then c.slices else 0 }

/-- `first_use_of_committed`: does claiming slice `i` charge it? Only where
slices are charged on first use, and for a committed slice never used. -/
def chargesFirstUse (c : Cfg) (s : State) (i : Nat) : Bool :=
  c.firstUse && s.committed i && !s.dirty i

/-- What `schedule_purge` does with a released slice. -/
inductive Sched
  /-- Nothing: pinned, preloading, no decommit on this host, or purging off. -/
  | skip
  /-- An immediate purge delay: purge it now, while still its owner. -/
  | now
  /-- Mark it for a later purge (`slices_purge`). -/
  | later
  deriving DecidableEq, Repr, Hashable

inductive Act
  /-- Claim a free range for a page (`ClaimedArenaSlices::try_claim`). -/
  | claim (a st n : Nat) (cmt : Bool)
  /-- Set up the next slice. `rep`: the OS reports a commit made now as
  zero. `keep`: a decommit made now left the memory committed. -/
  | setupNext (a : Agent) (rep keep : Bool)
  /-- After a decommit left memory committed, commit uncommitted slice `i`. -/
  | commitRest (a i : Nat) (rep : Bool)
  /-- Make the set-up range a page. -/
  | toPage (a : Agent)
  /-- Commit one more slice of a page that commits on demand
  (`alloc_fresh_page`, `extend_page_free`). -/
  | extend (a : Agent) (rep : Bool)
  /-- The page writes slice `i`. -/
  | use (a i : Nat)
  /-- Start giving the range back. -/
  | release (a : Agent)
  /-- Reconcile one slice (`reconcile_partial_commit`: slices committed on
  demand get their committed bit). -/
  | reconcileNext (a : Agent)
  /-- Schedule the purge of one slice (`keep` as for `purgeNext`). -/
  | scheduleNext (a : Agent) (how : Sched) (keep : Bool)
  /-- Give the range back (`slices_free.set_range`). -/
  | free (a : Agent)
  /-- A purger drains the purge bits of a range (`drain_aligned_ranges`). -/
  | drain (a st n : Nat)
  /-- It tries to claim the drained range (`try_clear_in_chunk`). -/
  | purgeClaim (a : Agent) (ok : Bool)
  /-- Purge the next slice of the claimed range (`purge_range`). -/
  | purgeNext (a : Agent) (keep : Bool)
  /-- Give the purged range back. -/
  | purgeFree (a : Agent)
  deriving DecidableEq, Repr

def inRange (st n i : Nat) : Bool := st ≤ i && i < st + n

/-- All of `st .. st+n-1` satisfies `f`. -/
def allIn (st n : Nat) (f : Nat → Bool) : Bool := (List.range' st n).all f

/-- How many of slices `0 .. N-1` satisfy `f`. -/
def cnt (N : Nat) (f : Nat → Bool) : Nat := (List.range N).countP f

/-- Decommit slice `i` (`os::decommit_effective` / `os::purge`). An
effective decommit clears the committed bit and its charge; one that leaves
the memory committed (`keep`, as POSIX release builds report) changes
nothing. Decommitting never makes bytes non-zero. -/
def decommit (s : State) (i : Nat) (keep : Bool) : State :=
  if keep then s
  else { s with acc := upd s.acc i false, committed := upd s.committed i false,
                stat := s.stat - 1 }

/-- Commit slice `i` (`os::commit`, which charges it) and set its committed
bit. The OS returns zeroed memory when it says so (`rep`); otherwise the bytes
are as they were. -/
def commitSlice (s : State) (i : Nat) (rep : Bool) : State :=
  { s with acc := upd s.acc i true, zero := upd s.zero i (s.zero i || rep),
           committed := upd s.committed i true, stat := s.stat + 1 }

/-- Charge a first use of slice `i` and mark it dirty (zeroed arenas; the
slices of others are all dirty already): `charge_first_use` and `mark_dirty`. -/
def touch (c : Cfg) (s : State) (i : Nat) : State :=
  let s := if chargesFirstUse c s i then { s with stat := s.stat + 1 } else s
  if c.initZero then { s with dirty := upd s.dirty i true } else s

def step (c : Cfg) (s : State) : Act → Option State
  | .claim a st n cmt =>
    if s.pc a = .idle ∧ 0 < n ∧ st + n ≤ c.slices ∧ allIn st n (fun i => s.owner i == none) then
      let all := allIn st n s.committed
      let none := allIn st n (fun i => !s.committed i)
      let iz := c.initZero && allIn st n (fun i => !s.dirty i)
      some { s with
        owner := fun i => if inRange st n i then some a else s.owner i
        pc := upd s.pc a (.setup st n cmt (!cmt && !all && !none) false iz (cmt && none) 0) }
    else none
  | .setupNext a rep keep =>
    match s.pc a with
    | .setup st n cmt partly kept iz fresh k =>
      if k < n then
        let i := st + k
        let s1 := touch c s i
        let (s2, kept', fresh') :=
          if cmt then
            (if s1.committed i then (s1, kept, fresh) else (commitSlice s1 i rep, kept, fresh && rep))
          else if partly && s1.committed i then (decommit s1 i keep, kept || keep, fresh)
          else (s1, kept, fresh)
        some { s2 with pc := upd s.pc a (.setup st n cmt partly kept' iz fresh' (k + 1)) }
      else none
    | _ => none
  | .commitRest a i rep =>
    match s.pc a with
    | .setup st n _ partly kept _ _ k =>
      if k = n ∧ partly ∧ kept ∧ inRange st n i ∧ s.committed i = false then
        some (commitSlice s i rep)
      else none
    | _ => none
  | .toPage a =>
    match s.pc a with
    | .setup st n cmt partly kept _ _ k =>
      if k = n then
        if allIn st n s.committed then some { s with pc := upd s.pc a (.page st n none) }
        else if !cmt && !(partly && kept) then some { s with pc := upd s.pc a (.page st n (some 0)) }
        else none
      else none
    | _ => none
  | .extend a rep =>
    match s.pc a with
    | .page st n (some b) =>
      if b < n then
        let s' := commitSlice s (st + b) rep
        -- On-demand commits do not set the committed bit until release.
        some { s' with committed := s.committed, pc := upd s.pc a (.page st n (some (b + 1))) }
      else none
    | _ => none
  | .use a i =>
    match s.pc a with
    | .page st n sc =>
      -- On demand, only the committed prefix is usable.
      if inRange st n i && sc.all (fun b => decide (i < st + b)) then
        some { s with zero := upd s.zero i false }
      else none
    | _ => none
  | .release a =>
    match s.pc a with
    | .page st n sc => some { s with pc := upd s.pc a (.releasing st n sc 0) }
    | _ => none
  | .reconcileNext a =>
    match s.pc a with
    | .releasing st n sc k =>
      if k < n then
        let s' := match sc with
          | some b => if k < b then { s with committed := upd s.committed (st + k) true } else s
          | none => s
        some { s' with pc := upd s.pc a (if k + 1 = n then .scheduling st n 0
                                         else .releasing st n sc (k + 1)) }
      else none
    | _ => none
  | .scheduleNext a how keep =>
    match s.pc a with
    | .scheduling st n k =>
      if k < n ∧ (c.pinned → how = .skip) then
        let i := st + k
        let s' := match how with
          | .skip => s
          | .now => if s.committed i && c.purgeDecommits then decommit s i keep else s
          | .later => { s with purgeReq := upd s.purgeReq i true }
        some { s' with pc := upd s.pc a (.scheduling st n (k + 1)) }
      else none
    | _ => none
  | .free a =>
    match s.pc a with
    | .scheduling st n k =>
      if k = n then
        some { s with
          owner := fun i => if inRange st n i then none else s.owner i
          pc := upd s.pc a .idle }
      else none
    | _ => none
  | .drain a st n =>
    if s.pc a = .idle ∧ 0 < n ∧ st + n ≤ c.slices ∧ allIn st n s.purgeReq then
      some { s with
        purgeReq := fun i => if inRange st n i then false else s.purgeReq i
        pc := upd s.pc a (.drained st n) }
    else none
  | .purgeClaim a ok =>
    match s.pc a with
    | .drained st n =>
      if ok then
        if allIn st n (fun i => s.owner i == none) then
          some { s with
            owner := fun i => if inRange st n i then some a else s.owner i
            pc := upd s.pc a (.purging st n 0) }
        else none
      else some { s with pc := upd s.pc a .idle }
    | _ => none
  | .purgeNext a keep =>
    match s.pc a with
    | .purging st n k =>
      if k < n then
        let i := st + k
        let s' := if s.committed i && c.purgeDecommits then decommit s i keep else s
        some { s' with pc := upd s.pc a (.purging st n (k + 1)) }
      else none
    | _ => none
  | .purgeFree a =>
    match s.pc a with
    | .purging st n k =>
      if k = n then
        some { s with
          owner := fun i => if inRange st n i then none else s.owner i
          pc := upd s.pc a .idle }
      else none
    | _ => none

end Rimalloc.Model.Commit
