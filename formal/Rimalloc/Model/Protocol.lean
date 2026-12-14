import Rimalloc.Model.Page

/-!
# L2: page ownership across threads, with publication views

This is the concurrent model. Threads allocate and free blocks in pages,
abandon pages, and find and claim abandoned pages through the arena's
`pages_abandoned` bitmap. Each step is one atomic action of the C code
(sequentially consistent interleaving). The owner's non-atomic work is a step
of its own, guarded only by "this thread holds the page", so any order of
owner-local work that a Rust version might choose is covered.

## Ownership

The low bit of `page->xthread_free` says whether some thread *holds* the page
(may touch its non-atomic fields). `holder` is that bit plus the name of the
thread, which the C code does not store. A thread gets the bit by

* allocating the page (`init`);
* pushing a remote free onto a page whose bit is clear (`push`, see
  `mi_free_block_mt`, `src/free.c`);
* claiming it from the abandoned bitmap (`find`, `claim`,
  `mi_arena_try_claim_abandoned`, `src/arena.c`);

and gives it up by `unown` (`mi_abandoned_page_unown`,
`mi_abandoned_page_unown_from_free`) or by freeing the page (`release`).

## Publication

Plain (non-atomic) memory is a set of locations `Loc`. For each location
the model tracks only whether a thread's view, or the message carried by an
atomic location, contains the *latest* write. That one bit is exact for the
question asked here: with versions, an access is race-free when the
thread's version equals the latest one, a write makes every other copy stale,
and the join of two copies is current when either is. A step that accesses a
location its thread does not have the latest write of is a data race, and
the step function reports it.

An acquire read-modify-write joins the location's message into the thread's
view; a release one joins the thread's view into the message. All atomic
operations here are read-modify-writes, so the message keeps earlier
releases (release sequences). Each atomic site has its ordering as a
parameter (`Orders`), so the same model shows which orderings the protocol
needs (`Rimalloc.Explore`) and proves that the chosen ones are enough
(`Rimalloc.Proofs.Protocol`).

Reads of block contents by the program, and handing a block to another
thread, are steps too (`use`, `handoff`). `handoff` assumes the program
synchronizes correctly when it passes a pointer, which is the program's
obligation, not the allocator's.
-/

namespace Rimalloc.Model

abbrev Tid := Nat
abbrev PageId := Nat

/-- Function update. -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (v : β) : α → β :=
  fun x => if x = a then v else f x

/-- Memory ordering of one atomic read-modify-write. -/
structure Ord where
  acq : Bool
  rel : Bool
  deriving DecidableEq, Repr

def Ord.relaxed : Ord := ⟨false, false⟩
def Ord.acquire : Ord := ⟨true, false⟩
def Ord.release : Ord := ⟨false, true⟩
def Ord.acqRel : Ord := ⟨true, true⟩

/-- The atomic sites whose ordering matters, with the C code they model. -/
inductive Site
  /-- `mi_free_block_mt`: CAS-push a block on `xthread_free` (and maybe take
  the owned bit). -/
  | push
  /-- `mi_page_thread_free_collect`: CAS `xthread_free` to empty. -/
  | collect
  /-- `mi_page_claim_ownership`: atomic or of the owned bit. -/
  | claim
  /-- `mi_abandoned_page_unown(_from_free)`: CAS clearing the owned bit. -/
  | unown
  /-- `_mi_arenas_page_abandon`: set the page's `pages_abandoned` bit. -/
  | mapSet
  /-- `mi_bitmap_try_find_and_claim`: clear a set abandoned bit. -/
  | findClear
  /-- `keep_abandoned`: set the bit again after a failed claim. -/
  | rearm
  /-- `mi_bitmap_clear_once_set` in `_mi_arenas_page_unabandon`. -/
  | unmapClear
  /-- `_mi_arenas_page_free`: give the page's slices back to the arena. -/
  | pageFree
  /-- Arena page allocation: claim free slices for a new page
  (`mi_bbitmap_try_find_and_clearN`). -/
  | pageAlloc
  deriving DecidableEq, Repr

def Site.all : List Site :=
  [.push, .collect, .claim, .unown, .mapSet, .findClear, .rearm, .unmapClear,
   .pageFree, .pageAlloc]

/-- An ordering for every atomic site. -/
abbrev Orders := Site → Ord

/-- Plain memory locations. -/
inductive Loc
  /-- The page's non-atomic fields (`free`, `local_free`, `used`,
  `capacity`, flags, queue links). Only the holder touches them. -/
  | fields (p : PageId)
  /-- The page header memory and the page's page-map entries: written when
  the page is initialised and registered (`_mi_page_map_register`) and when
  it is unregistered on release. Atomic accesses to `xthread_free`, and the
  page-map lookup of a `free` (`_mi_ptr_page`), must not race with those
  writes. -/
  | hdr (p : PageId)
  /-- The memory of block `i`: program data, or the free-list link. -/
  | blk (p : PageId) (i : Nat)
  /-- Thread `t`'s atomic accesses to page `p`'s `xthread_free` word. Only
  `t` writes this location; it lets the model ask whether those accesses
  happen before the page memory is reused. -/
  | acc (t : Tid) (p : PageId)
  deriving DecidableEq, Repr, Hashable

/-- The page a location belongs to. -/
def Loc.page : Loc → PageId
  | .fields p => p
  | .hdr p => p
  | .blk p _ => p
  | .acc _ p => p

@[simp] theorem Loc.page_fields (p : PageId) : (Loc.fields p).page = p := rfl
@[simp] theorem Loc.page_hdr (p : PageId) : (Loc.hdr p).page = p := rfl
@[simp] theorem Loc.page_blk (p : PageId) (i : Nat) : (Loc.blk p i).page = p := rfl
@[simp] theorem Loc.page_acc (t : Tid) (p : PageId) : (Loc.acc t p).page = p := rfl

/-- Which latest writes a thread (or a message) has seen. -/
abbrev View := Loc → Bool

def View.join (v w : View) : View := fun l => v l || w l

/-- Where a page is in its life. -/
inductive Mode
  /-- Not a page: its slices are free in the arena. -/
  | dead
  /-- In thread `t`'s theap. -/
  | theap (t : Tid)
  /-- Abandoned, not in the arena's abandoned bitmap (full pages). -/
  | abandoned
  /-- Abandoned and in the bitmap (`MI_THREADID_ABANDONED_MAPPED`). -/
  | mapped
  /-- Taken out of the bitmap by a successful claim. The C flag still says
  "mapped" until the claimer sets the theap; the distinction is ghost. -/
  | claimed
  deriving DecidableEq, Repr, Hashable

/-- Where a thread is in the multi-step claim of `mi_bitmap_try_find_and_claim`. -/
inductive Pc
  | idle
  /-- Cleared `p`'s bit and is about to try `mi_page_claim_ownership`. -/
  | claiming (p : PageId)
  /-- The claim failed; the bit must be set again. -/
  | rearm (p : PageId)
  deriving DecidableEq, Repr, Hashable

/-- Size of a model instance: thread ids are below `threads`, every page has
`blocks` blocks, heaps use page ids below `pages` (the page protocol alone
does not bound them), and the arena has `slices` slices of `sliceSize`
bytes. -/
structure Cfg where
  threads : Nat
  blocks : Nat
  pages : Nat
  slices : Nat
  sliceSize : Nat

/-- The global state. -/
structure State where
  page : PageId → Page
  mode : PageId → Mode
  /-- The owned bit of `xthread_free`, with the name of the thread. -/
  holder : PageId → Option Tid
  /-- The page's bit in the arena's abandoned bitmap. -/
  bit : PageId → Bool
  pc : Tid → Pc
  /-- The block a thread pushed when it took the page through a free
  (`mt_free` in `mi_free_try_collect_mt`). It may collect below it without an
  atomic operation (`_mi_page_free_collect_partly`). Ghost. -/
  anchor : Tid → PageId → Option Nat
  /-- Which thread the program uses an allocated block from. Ghost. -/
  user : PageId → Nat → Option Tid
  view : Tid → View
  msgTf : PageId → View
  msgBit : PageId → View
  /-- What the arena's slice bitmap publishes, per slice: the view of the
  thread that last freed the slice (`mi_bbitmap_setN`, release). -/
  msgSlice : Nat → View
  /-- The page id has been used. A page id names one page for its whole
  life; a new page on reused slices gets a new id. -/
  born : PageId → Bool
  /-- The run of slices the page lives on: first slice and count. -/
  area : PageId → Nat × Nat
  /-- The page's block size. -/
  bsize : PageId → Nat
  /-- Which page holds each slice: the arena's `slices_free` bitmap with the
  owner's name, and the page map (`_mi_page_map_register`). -/
  sliceOwner : Nat → Option PageId
  /-- The last page that lived on each slice. Ghost. -/
  lastOcc : Nat → Option PageId
  /-- The pages that lived on this page's slices just before it. Ghost. -/
  prior : PageId → List PageId

/-- The initial state: no pages, nothing written yet. -/
def State.init : State where
  page := fun _ => Page.empty 0
  mode := fun _ => .dead
  holder := fun _ => none
  bit := fun _ => false
  pc := fun _ => .idle
  anchor := fun _ _ => none
  user := fun _ _ => none
  view := fun _ _ => true
  msgTf := fun _ _ => true
  msgBit := fun _ _ => true
  msgSlice := fun _ _ => true
  born := fun _ => false
  area := fun _ => (0, 0)
  bsize := fun _ => 0
  sliceOwner := fun _ => none
  lastOcc := fun _ => none
  prior := fun _ => []

/-- The actions. `t` is always the acting thread. -/
inductive Act
  /-- Claim free slices `st .. st+n-1` and make them page `p` of `t`'s theap,
  with blocks of `bs` bytes. `p` is a page id never used before. -/
  | init (t : Tid) (p : PageId) (st n bs : Nat)
  /-- The holder unregisters an empty page and frees it back to the arena. -/
  | release (t : Tid) (p : PageId)
  /-- The holder pops a block off `free` for the program in `t`, for a request
  of `size` bytes aligned to `align`. -/
  | alloc (t : Tid) (p : PageId) (size align : Nat)
  /-- The holder frees a block the program in `t` holds onto `localFree`. -/
  | freeLocal (t : Tid) (p : PageId) (b : Nat)
  /-- The holder takes all of `tf` with an atomic swap. -/
  | collect (t : Tid) (p : PageId)
  /-- The holder collects the part of `tf` below its anchor, non-atomically. -/
  | collectPartly (t : Tid) (p : PageId)
  | moveLocal (t : Tid) (p : PageId)
  | extend (t : Tid) (p : PageId) (n : Nat)
  /-- Leave the theap (`_mi_page_abandon`, `mi_page_set_theap(page,NULL)`). -/
  | abandon (t : Tid) (p : PageId)
  /-- Put an abandoned page in the bitmap. -/
  | map (t : Tid) (p : PageId)
  /-- Take a mapped page out of the bitmap, waiting until the bit is set. -/
  | unmap (t : Tid) (p : PageId)
  /-- Put an abandoned or claimed page into `t`'s theap. -/
  | reclaim (t : Tid) (p : PageId)
  /-- Clear the owned bit. -/
  | unown (t : Tid) (p : PageId)
  /-- The program in `t` frees block `b` from another thread. -/
  | push (t : Tid) (p : PageId) (b : Nat)
  /-- The program in `t` reads or writes block `b`. -/
  | use (t : Tid) (p : PageId) (b : Nat)
  /-- The program passes block `b` from `t` to `u`. -/
  | handoff (t u : Tid) (p : PageId) (b : Nat)
  /-- Find `p`'s bit set and clear it. -/
  | find (t : Tid) (p : PageId)
  /-- Try to take the owned bit of the page just found. -/
  | claim (t : Tid) (p : PageId)
  /-- Set the bit again after a failed claim. -/
  | rearm (t : Tid) (p : PageId)
  deriving DecidableEq, Repr

/-- The thread taking a step of the page protocol. -/
def Act.actor : Act → Tid
  | .init t _ _ _ _ | .release t _ | .alloc t _ _ _ | .freeLocal t _ _ | .collect t _ | .collectPartly t _
  | .moveLocal t _ | .extend t _ _ | .abandon t _ | .map t _ | .unmap t _ | .reclaim t _
  | .unown t _ | .push t _ _ | .use t _ _ | .handoff t _ _ _ | .find t _ | .claim t _
  | .rearm t _ => t

/-- The page a step of the page protocol is about. -/
def Act.page : Act → PageId
  | .init _ p _ _ _ | .release _ p | .alloc _ p _ _ | .freeLocal _ p _ | .collect _ p | .collectPartly _ p
  | .moveLocal _ p | .extend _ p _ | .abandon _ p | .map _ p | .unmap _ p | .reclaim _ p
  | .unown _ p | .push _ p _ | .use _ p _ | .handoff _ _ p _ | .find _ p | .claim _ p
  | .rearm _ p => p

/-- A state in the middle of a step, with a flag that records a race. -/
structure Out where
  s : State
  race : Bool

namespace Out

/-- `t` accesses plain location `l`: a race unless `t` has seen the latest
write. Every access counts as a write, which is conservative (it would
also flag two concurrent reads, but no location here has those). -/
def touch (o : Out) (t : Tid) (l : Loc) : Out :=
  { race := o.race || !o.s.view t l,
    s := { o.s with
      view := fun u k => if k = l then decide (u = t) else o.s.view u k
      msgTf := fun p k => if k = l then false else o.s.msgTf p k
      msgBit := fun p k => if k = l then false else o.s.msgBit p k
      msgSlice := fun j k => if k = l then false else o.s.msgSlice j k } }

def touchAll (o : Out) (t : Tid) (ls : List Loc) : Out := ls.foldl (fun o l => o.touch t l) o

/-- `t` must have seen the latest write of `l`, without writing it. -/
def check (o : Out) (t : Tid) (l : Loc) : Out := { o with race := o.race || !o.s.view t l }

def checkAll (o : Out) (t : Tid) (ls : List Loc) : Out := ls.foldl (fun o l => o.check t l) o

/-- An atomic read-modify-write on page `p`'s `xthread_free`. The access
itself must not race with the plain write that initialised the header. -/
def rmwTf (o : Out) (ord : Ord) (t : Tid) (p : PageId) : Out :=
  let o := if ord.acq then { o with s := { o.s with view := upd o.s.view t ((o.s.view t).join (o.s.msgTf p)) } } else o
  let o := (o.check t (.hdr p)).touch t (.acc t p)
  if ord.rel then { o with s := { o.s with msgTf := upd o.s.msgTf p ((o.s.msgTf p).join (o.s.view t)) } } else o

/-- An atomic read-modify-write on page `p`'s abandoned bit. The bitmap is
arena metadata that outlives pages, so it has no lifetime check. -/
def rmwBit (o : Out) (ord : Ord) (t : Tid) (p : PageId) : Out :=
  let o := if ord.acq then { o with s := { o.s with view := upd o.s.view t ((o.s.view t).join (o.s.msgBit p)) } } else o
  if ord.rel then { o with s := { o.s with msgBit := upd o.s.msgBit p ((o.s.msgBit p).join (o.s.view t)) } } else o

/-- Atomic read-modify-writes on the arena's slice bitmap, one for each
slice in `js` (claiming or freeing a run of slices). -/
def rmwSlices (o : Out) (ord : Ord) (t : Tid) (js : List Nat) : Out :=
  let o := if ord.acq then
    { o with s := { o.s with view := upd o.s.view t (fun l => o.s.view t l || js.any fun j => o.s.msgSlice j l) } }
  else o
  if ord.rel then
    { o with s := { o.s with msgSlice := fun j => if j ∈ js then (o.s.msgSlice j).join (o.s.view t) else o.s.msgSlice j } }
  else o

def map (o : Out) (f : State → State) : Out := { o with s := f o.s }

end Out

/-- All locations of page `p`'s memory. -/
def pageLocs (c : Cfg) (p : PageId) : List Loc :=
  .hdr p :: .fields p :: (List.range c.blocks).map (Loc.blk p)

/-- All threads' accesses to page `p`'s `xthread_free`. -/
def accLocs (c : Cfg) (p : PageId) : List Loc := (List.range c.threads).map (Loc.acc · p)

def blkLocs (p : PageId) (bs : List Nat) : List Loc := bs.map (Loc.blk p)

/-- Every location of page `p`. -/
def locs (c : Cfg) (p : PageId) : List Loc := pageLocs c p ++ accLocs c p

/-- Slices `st .. st+n-1`. -/
def sliceRange (st n : Nat) : List Nat := List.range' st n

/-- Position just after block `b` in a list (for `collectPartly`). -/
def afterIdx (b : Nat) (l : List Nat) : Nat := l.idxOf b + 1

/-- One step. `none` when the action is not enabled. The `Bool` is `true`
when the step races. -/
def step (c : Cfg) (ord : Orders) (s : State) : Act → Option Out
  | .init t p st n bs =>
    if t < c.threads ∧ s.born p = false ∧ 0 < n ∧ st + n ≤ c.slices ∧ 0 < bs ∧
        c.blocks * bs ≤ n * c.sliceSize ∧ (sliceRange st n).all (fun j => s.sliceOwner j == none) then
      let qs := (sliceRange st n).filterMap s.lastOcc
      let o : Out := ⟨s, false⟩
      let o := o.rmwSlices (ord .pageAlloc) t (sliceRange st n)
      let o := o.checkAll t (qs.flatMap (locs c))
      let o := o.touchAll t (pageLocs c p)
      some (o.map fun s => { s with
        page := upd s.page p (Page.empty c.blocks)
        mode := upd s.mode p (.theap t)
        holder := upd s.holder p (some t)
        user := upd s.user p (fun _ => none)
        msgTf := upd s.msgTf p (fun _ => false)
        born := upd s.born p true
        area := upd s.area p (st, n)
        bsize := upd s.bsize p bs
        sliceOwner := fun j => if j ∈ sliceRange st n then some p else s.sliceOwner j
        lastOcc := fun j => if j ∈ sliceRange st n then some p else s.lastOcc j
        prior := upd s.prior p qs })
    else none
  | .release t p =>
    if s.holder p = some t ∧ (s.mode p = .theap t ∨ s.mode p = .abandoned ∨ s.mode p = .claimed)
        ∧ (s.page p).used = 0 then
      let js := sliceRange (s.area p).1 (s.area p).2
      let o : Out := (⟨s, false⟩ : Out).touchAll t [.fields p, .hdr p]
      let o := o.rmwSlices (ord .pageFree) t js
      some (o.map fun s => { s with
        mode := upd s.mode p .dead
        holder := upd s.holder p none
        anchor := upd s.anchor t (upd (s.anchor t) p none)
        sliceOwner := fun j => if j ∈ js then none else s.sliceOwner j })
    else none
  | .alloc t p size align =>
    if s.holder p = some t ∧ size ≤ s.bsize p ∧ align ∣ (s.area p).1 * c.sliceSize ∧
        align ∣ s.bsize p then
      match (s.page p).alloc with
      | some (b, pg) =>
        let o : Out := (⟨s, false⟩ : Out).touchAll t [.fields p, .blk p b]
        some (o.map fun s => { s with
          page := upd s.page p pg
          user := upd s.user p (upd (s.user p) b (some t)) })
      | none => none
    else none
  | .freeLocal t p b =>
    if s.holder p = some t ∧ s.user p b = some t then
      match (s.page p).freeLocal b with
      | some pg =>
        let o : Out := (⟨s, false⟩ : Out).touchAll t [.blk p b, .fields p]
        some (o.map fun s => { s with
          page := upd s.page p pg
          user := upd s.user p (upd (s.user p) b none) })
      | none => none
    else none
  | .collect t p =>
    if s.holder p = some t ∧ (s.page p).tf ≠ [] then
      let o : Out := (⟨s, false⟩ : Out).rmwTf (ord .collect) t p
      let o := o.touchAll t (.fields p :: blkLocs p (s.page p).tf)
      some (o.map fun s => { s with
        page := upd s.page p ((s.page p).collectFrom 0)
        anchor := upd s.anchor t (upd (s.anchor t) p none) })
    else none
  | .collectPartly t p =>
    match s.anchor t p with
    | some b =>
      if s.holder p = some t ∧ b ∈ (s.page p).tf then
        let n := afterIdx b (s.page p).tf
        let o : Out := (⟨s, false⟩ : Out).touchAll t
          (.fields p :: .blk p b :: blkLocs p ((s.page p).tf.drop n))
        some (o.map fun s => { s with page := upd s.page p ((s.page p).collectFrom n) })
      else none
    | none => none
  | .moveLocal t p =>
    if s.holder p = some t then
      let o : Out := (⟨s, false⟩ : Out).touchAll t (.fields p :: blkLocs p (s.page p).localFree)
      some (o.map fun s => { s with page := upd s.page p (s.page p).moveLocal })
    else none
  | .extend t p n =>
    if s.holder p = some t then
      match (s.page p).extend n with
      | some pg =>
        let o : Out := (⟨s, false⟩ : Out).touchAll t
          (.fields p :: blkLocs p (List.range' (s.page p).capacity n))
        some (o.map fun s => { s with page := upd s.page p pg })
      | none => none
    else none
  | .abandon t p =>
    if s.holder p = some t ∧ s.mode p = .theap t then
      let o : Out := (⟨s, false⟩ : Out).touch t (.fields p)
      some (o.map fun s => { s with mode := upd s.mode p .abandoned })
    else none
  | .map t p =>
    if s.holder p = some t ∧ s.mode p = .abandoned then
      let o : Out := (⟨s, false⟩ : Out).touch t (.fields p)
      let o := o.rmwBit (ord .mapSet) t p
      some (o.map fun s => { s with
        mode := upd s.mode p .mapped
        bit := upd s.bit p true })
    else none
  | .unmap t p =>
    if s.holder p = some t ∧ s.mode p = .mapped ∧ s.bit p = true then
      let o : Out := (⟨s, false⟩ : Out).rmwBit (ord .unmapClear) t p
      let o := o.touch t (.fields p)
      some (o.map fun s => { s with
        mode := upd s.mode p .abandoned
        bit := upd s.bit p false })
    else none
  | .reclaim t p =>
    if s.holder p = some t ∧ (s.mode p = .abandoned ∨ s.mode p = .claimed) then
      let o : Out := (⟨s, false⟩ : Out).touch t (.fields p)
      some (o.map fun s => { s with
        mode := upd s.mode p (.theap t)
        anchor := upd s.anchor t (upd (s.anchor t) p none) })
    else none
  | .unown t p =>
    if s.holder p = some t ∧ (s.mode p = .abandoned ∨ s.mode p = .mapped)
        ∧ (s.page p).tf.length < (s.page p).used then
      let o : Out := (⟨s, false⟩ : Out).touch t (.fields p)
      let o := o.rmwTf (ord .unown) t p
      some (o.map fun s => { s with
        holder := upd s.holder p none
        anchor := upd s.anchor t (upd (s.anchor t) p none) })
    else none
  | .push t p b =>
    if s.user p b = some t then
      match (s.page p).pushTF b with
      | some pg =>
        let o : Out := (⟨s, false⟩ : Out).touch t (.blk p b)
        let o := o.rmwTf (ord .push) t p
        let take := (s.holder p).isNone
        some (o.map fun s => { s with
          page := upd s.page p pg
          user := upd s.user p (upd (s.user p) b none)
          holder := if take then upd s.holder p (some t) else s.holder
          anchor := if take then upd s.anchor t (upd (s.anchor t) p (some b)) else s.anchor })
      | none => none
    else none
  | .use t p b =>
    if s.user p b = some t then
      some ((⟨s, false⟩ : Out).touch t (.blk p b))
    else none
  | .handoff t u p b =>
    if s.user p b = some t ∧ u < c.threads then
      some ⟨{ s with
        user := upd s.user p (upd (s.user p) b (some u))
        view := upd s.view u ((s.view u).join (s.view t)) }, false⟩
    else none
  | .find t p =>
    if t < c.threads ∧ s.pc t = .idle ∧ s.bit p = true then
      let o : Out := (⟨s, false⟩ : Out).rmwBit (ord .findClear) t p
      some (o.map fun s => { s with
        bit := upd s.bit p false
        pc := upd s.pc t (.claiming p) })
    else none
  | .claim t p =>
    if s.pc t = .claiming p then
      let o : Out := (⟨s, false⟩ : Out).rmwTf (ord .claim) t p
      if (s.holder p).isNone then
        some (o.map fun s => { s with
          holder := upd s.holder p (some t)
          mode := upd s.mode p .claimed
          pc := upd s.pc t .idle })
      else
        some (o.map fun s => { s with pc := upd s.pc t (.rearm p) })
    else none
  | .rearm t p =>
    if s.pc t = .rearm p then
      let o : Out := (⟨s, false⟩ : Out).rmwBit (ord .rearm) t p
      some (o.map fun s => { s with
        bit := upd s.bit p true
        pc := upd s.pc t .idle })
    else none

/-- The orderings mimalloc 3.3.2 uses at each site. -/
def mimallocOrders : Orders
  | .push => .acqRel        -- mi_atomic_cas_weak_acq_rel
  | .collect => .acqRel     -- mi_atomic_cas_weak_acq_rel ("release is enough?")
  | .claim => .acqRel       -- mi_atomic_or_acq_rel
  | .unown => .acqRel       -- mi_atomic_cas_weak_acq_rel
  | .mapSet => .acqRel      -- mi_bfield_atomic_set: mi_atomic_or_acq_rel
  | .findClear => .acqRel   -- mi_bfield_atomic_try_clear: mi_atomic_cas_*_acq_rel
  | .rearm => .acqRel       -- mi_bchunk_set: mi_atomic_or_acq_rel
  | .unmapClear => .acqRel  -- mi_bchunk_clear_once_set: mi_atomic_cas_*_acq_rel
  | .pageFree => .acqRel    -- arena bitmaps: acq_rel read-modify-writes
  | .pageAlloc => .acqRel

end Rimalloc.Model
