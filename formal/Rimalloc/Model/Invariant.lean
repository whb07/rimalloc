import Rimalloc.Model.Protocol

/-!
# The protocol invariant

`PageInv c s p` is what holds of page `p` in every reachable state,
`SliceInv c s j` what holds of arena slice `j`; `Inv` adds one per-thread
fact. `Rimalloc.Proofs.Protocol` proves it is
inductive and that no step races while it holds. The structural part reads
as the rules of the protocol:

* a dead page has no holder, no bit, no claimer and no block in use;
* a page in a theap is held by that thread;
* the abandoned bit is only set on a mapped page; a thread that cleared it
  to claim the page is the only one, and while the bit is clear on a mapped
  page such a claimer exists, so `mi_bitmap_clear_once_set` always ends;
* nobody holds a live page only if it still has an allocated block, whose
  free will take it (the page is never stranded).

The publication part says who has seen the latest write of each location of
the page: the holder has seen the page fields, the header and every block
not in use by the program; with no holder, the `xthread_free` message
carries them; a thread using a block has seen it; and every thread's last
atomic access to `xthread_free` is seen by the holder, or carried by a
message the next holder or the releasing owner will acquire.
-/

namespace Rimalloc.Model

/-- `t` is between clearing `p`'s abandoned bit and setting it again (or
claiming the page). -/
def Claiming (s : State) (t : Tid) (p : PageId) : Prop :=
  s.pc t = .claiming p ∨ s.pc t = .rearm p

/-- `u`'s last access to page `p`'s `xthread_free` is carried by the
abandoned bitmap: in its message while the page is mapped, or in the view
of the thread now claiming the page. -/
def BitCov (c : Cfg) (s : State) (p : PageId) (u : Tid) : Prop :=
  (s.mode p = .mapped ∧ s.msgBit p (.acc u p) = true) ∨
  ∃ w, w < c.threads ∧ Claiming s w p ∧ s.view w (.acc u p) = true

structure PageInv (c : Cfg) (s : State) (p : PageId) : Prop where
  -- Structure.
  live : s.mode p ≠ .dead → (s.page p).Inv ∧ (s.page p).reserved = c.blocks
  deadHolder : s.mode p = .dead → s.holder p = none
  bitMapped : s.bit p = true → s.mode p = .mapped
  theapHolder : ∀ t, s.mode p = .theap t → s.holder p = some t
  claimedHolder : s.mode p = .claimed → s.holder p ≠ none
  holderLt : ∀ t, s.holder p = some t → t < c.threads
  claimer : ∀ t, Claiming s t p → t < c.threads ∧ s.mode p = .mapped ∧ s.bit p = false
  claimerUnique : ∀ t u, Claiming s t p → Claiming s u p → t = u
  waitEnds : s.mode p = .mapped → s.bit p = false → ∃ t, Claiming s t p
  userAlloc : ∀ b t, s.user p b = some t →
    b ∈ (s.page p).allocated ∧ s.mode p ≠ .dead ∧ t < c.threads
  allocUser : s.mode p ≠ .dead → ∀ b ∈ (s.page p).allocated, s.user p b ≠ none
  notStranded : s.mode p ≠ .dead → s.holder p = none → (s.page p).allocated ≠ []
  anchor : ∀ t b, s.anchor t p = some b → s.holder p = some t ∧ b ∈ (s.page p).tf
  anchorMode : ∀ t b, s.anchor t p = some b → s.mode p = .abandoned ∨ s.mode p = .mapped
  -- Publication.
  ownFields : ∀ t, s.holder p = some t →
    s.view t (.fields p) = true ∧ s.view t (.hdr p) = true
  ownBlocks : ∀ t, s.holder p = some t → ∀ b < c.blocks,
    b ∉ (s.page p).allocated → b ∉ (s.page p).tf → s.view t (.blk p b) = true
  tfBlocks : ∀ t, s.holder p = some t → ∀ b ∈ (s.page p).tf,
    s.msgTf p (.blk p b) = true ∨ s.view t (.blk p b) = true
  freeFields : s.mode p ≠ .dead → s.holder p = none →
    s.msgTf p (.fields p) = true ∧ s.msgTf p (.hdr p) = true
  freeBlocks : s.mode p ≠ .dead → s.holder p = none → ∀ b < c.blocks,
    b ∉ (s.page p).allocated → s.msgTf p (.blk p b) = true
  anchorBlocks : ∀ t b, s.anchor t p = some b → s.view t (.blk p b) = true ∧
    ∀ x ∈ (s.page p).tf.drop (afterIdx b (s.page p).tf), s.view t (.blk p x) = true
  userView : ∀ b t, s.user p b = some t →
    s.view t (.blk p b) = true ∧ s.view t (.hdr p) = true
  claimerHdr : ∀ t, Claiming s t p → s.view t (.hdr p) = true
  claimerBit : ∀ t, s.pc t = .claiming p → ∀ u < c.threads,
    s.msgBit p (.acc u p) = true → s.view t (.acc u p) = true
  bitHdr : s.bit p = true → s.msgBit p (.hdr p) = true
  accHeld : ∀ t, s.holder p = some t → ∀ u < c.threads,
    s.view t (.acc u p) = true ∨ (s.msgTf p (.acc u p) = true ∧ (s.page p).tf ≠ []) ∨
    BitCov c s p u
  accFree : s.mode p ≠ .dead → s.holder p = none → ∀ u < c.threads,
    s.msgTf p (.acc u p) = true ∨ BitCov c s p u
  /-- A page id not used yet: dead, with no prior pages, and nobody has
  written its memory locations. -/
  unborn : s.born p = false →
    s.mode p = .dead ∧ s.prior p = [] ∧ ∀ t, ∀ l ∈ locs c p, s.view t l = true
  /-- A live page has a sensible geometry inside the arena. -/
  geom : s.mode p ≠ .dead → s.born p = true ∧ 0 < s.bsize p ∧
    s.boff p + c.blocks * s.bsize p ≤ (s.area p).2 * c.sliceSize ∧ 0 < (s.area p).2 ∧
    (s.area p).1 + (s.area p).2 ≤ c.slices ∧ s.preg p ≤ (s.area p).2
  /-- The pointer handed out for an allocated block points inside it, and
  inside the slices the page map registers. -/
  adjIn : ∀ b, b ∈ (s.page p).allocated → s.uadj p b < s.bsize p ∧
    s.boff p + b * s.bsize p + s.uadj p b < s.preg p * c.sliceSize

/-- What holds of slice `j` of the arena. A held slice belongs to a live
page whose run contains it, and every slice of a live page is held by it. A
free slice's last page is dead, and the slice's message carries every
location of that page: whoever claims the slice next has seen every access
to the memory's previous page. -/
structure SliceInv (c : Cfg) (s : State) (j : Nat) : Prop where
  owner : ∀ p, s.sliceOwner j = some p →
    s.mode p ≠ .dead ∧ j ∈ sliceRange (s.area p).1 (s.area p).2 ∧ s.lastOcc j = some p
  cover : ∀ p, s.mode p ≠ .dead → j ∈ sliceRange (s.area p).1 (s.area p).2 →
    s.sliceOwner j = some p
  last : ∀ q, s.lastOcc j = some q → s.born q = true
  free : s.sliceOwner j = none → ∀ q, s.lastOcc j = some q →
    s.mode q = .dead ∧ ∀ l ∈ locs c q, s.msgSlice j l = true
  /-- The page map names exactly the live page whose registered slices
  hold `j`, or nothing. -/
  reg : ∀ q, s.pmap j = some q ↔ (s.mode q ≠ .dead ∧ j ∈ sliceRange (s.area q).1 (s.preg q))

/-- The invariant of the whole state. -/
structure Inv (c : Cfg) (s : State) : Prop where
  page : ∀ p, PageInv c s p
  slice : ∀ j, SliceInv c s j
  /-- Only `t` writes `acc t p`, so `t` always has its latest write. -/
  ownAcc : ∀ t p, s.view t (.acc t p) = true

/-- The orderings the protocol needs. `Rimalloc.Explore` finds a race for
each one that is dropped; `Rimalloc.Proofs.Protocol` proves they suffice. -/
def requiredOrders : Orders
  | .push => .acqRel
  | .collect => .acquire
  | .claim => .acquire
  | .unown => .release
  | .mapSet => .release
  | .findClear => .acquire
  | .rearm => .release
  | .unmapClear => .acquire
  | .pageFree => .release
  | .pageAlloc => .acquire

/-- `ord` is at least as strong as `requiredOrders` at every site. -/
def Sufficient (ord : Orders) : Prop :=
  ∀ x, ((requiredOrders x).acq = true → (ord x).acq = true) ∧
       ((requiredOrders x).rel = true → (ord x).rel = true)

end Rimalloc.Model
