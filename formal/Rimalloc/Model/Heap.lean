import Rimalloc.Model.Protocol

/-!
# Heaps: destroy (`rimalloc` v2)

First-class heaps let any thread allocate in any heap through a per-thread
*theap*. `rimalloc` v2 removed `mi_heap_delete` / page migration and exposes
only `mi_heap_destroy` (called by `Heap::drop` in the safe API and by
`rimalloc_heap_destroy` in the C API). Destruction:

1. unlinks the heap from `subproc.heaps` and frees its theaps
   (`mi_heap_teardown_owned` → `mi_heap_free_theaps_in`). For each theap with
   live pages, `mi_theap_detach_pages_for_heap_teardown` clears its queues,
   sets the owned bit on every active page (`claim_ownership`), clears
   `page->theap` (marking the page abandoned), and pushes non-arena (OS) pages
   onto `heap.os_abandoned_pages`;
2. walks every remaining arena page (`(*arena_pages).pages` bitmaps) and every
   OS page (`heap.os_abandoned_pages`) in `_mi_heap_destroy_pages`. Each page
   is claimed if previously abandoned and unowned (`try_claim_ownership`),
   unabandoned (clearing its abandoned bitmap bit or removing it from
   `os_abandoned_pages`), drained of prior remote frees, and freed with all of
   its live blocks (`mi_heap_destroy_page`).

Unlike upstream mimalloc 3.3.2, `rimalloc` v2 unconditionally tracks and
destroys OS-backed pages alongside arena pages, and leaves no live pages behind
at `delFinish` (so no post-destroy synchronisation barrier is needed for later
local frees).

Taking over a heap's pages is only sound if nobody else is using the heap. This
model states that precondition as guards and proves it is enough
(`Rimalloc.Proofs.Heap`, `Rimalloc.Proofs.HeapThreadId`); `lake exe explore`
shows that each part of it is needed:

* **Quiescent at the start (`delStart`).** No allocation, free, or claim in the
  heap is in progress: every live page (arena or OS-backed) is in a theap or
  unowned, has no pending over-aligned interior-flag mark, and no thread is
  claiming it. Every earlier access to the heap's pages and blocks happens
  before the destroy (the model grants `inHeap c s h` to the destroying
  thread's view; in a program this is the caller's synchronisation).
* **Nothing else touches the heap while it is destroyed.** No thread allocates
  in it, claims its pages, frees its blocks (locally or remotely), or reads or
  writes its blocks during or after the call.

While a heap is being destroyed, only the destroying thread acts on its pages,
and only through the steps of the walk (`allowed`, `delClaim`, `delDestroy`,
`delFinish`). Unrelated heaps (including heap 0, the main heap) are unaffected.

Heap 0 is the main heap; it is never destroyed via `mi_heap_destroy`. Heaps are
never reused.
-/

namespace Rimalloc.Model

abbrev HeapId := Nat

inductive HeapState
  | live
  /-- Thread `d` is destroying the heap and freeing all its pages and blocks. -/
  | destroying (d : Tid)
  | deleted
  deriving DecidableEq, Repr, Hashable

@[simp] def HeapState.isDestroying : HeapState → Bool
  | .destroying _ => true
  | _ => false

/-- The state of the page protocol, plus which heap each page belongs to
(`page->heap`), the state of each heap, and whether the page is OS-backed. -/
structure HState extends State where
  heapOf : PageId → HeapId
  heap : HeapId → HeapState
  /-- The page's memory came straight from the OS, not from an arena
  (`page->memid.memkind != MI_MEM_ARENA`): huge alignments, objects larger
  than an arena allows, or arena exhaustion. OS pages are never put in
  `pages_abandoned`, and rimalloc v2 destroys them alongside arena pages via
  `os_abandoned_pages`. -/
  os : PageId → Bool

def HState.init : HState :=
  { State.init with
    heapOf := fun _ => 0
    heap := fun _ => .live
    os := fun _ => false }

/-- Which steps of the page protocol a heap's state allows. Page
initialisation goes through `HAct.init`. An OS page is never put in an
abandoned bitmap (`_mi_arenas_page_abandon_internal`). While a heap is being
destroyed, only the destroying thread acts on its pages, and only to take a
mapped arena page out of the abandoned bitmap or to free an empty page; no
allocation, free, or block access in that heap is allowed. Unrelated heaps
(including heap 0) are unaffected. -/
def allowed (s : HState) (a : Act) : Bool :=
  match a with
  | .init _ _ _ _ _ _ => false
  | .map _ p => !s.os p && allowedHeap s a
  | _ => allowedHeap s a
where
  allowedHeap (s : HState) (a : Act) : Bool :=
    match s.heap (s.heapOf a.page) with
    | .destroying d =>
      match a with
      | .unmap t _ | .release t _ => t == d
      | _ => false
    | _ => true

def Mode.isTheap : Mode → Bool
  | .theap _ => true
  | _ => false

/-- No allocation, free, or claim in heap `h` is in progress: each live page
of `h` (arena or OS-backed) is in a theap or unowned, has no pending
over-aligned interior-flag mark, and no thread is claiming it. -/
def quiescent (c : Cfg) (s : HState) (h : HeapId) : Bool :=
  (List.range c.pages).all fun p =>
    !(s.heapOf p == h && s.mode p != .dead) ||
    ((s.holder p == none || (s.mode p).isTheap) &&
     (List.range c.blocks).all (fun b => !s.pending p b) &&
     (List.range c.threads).all fun t => !(s.pc t == .claiming p || s.pc t == .rearm p))

/-- `l` is a location of a live page of heap `h`. -/
def inHeap (c : Cfg) (s : HState) (h : HeapId) (l : Loc) : Bool :=
  decide (l.page < c.pages) && s.heapOf l.page == h && s.mode l.page != .dead

inductive HAct
  /-- A step of the page protocol, if the heap allows it. -/
  | core (a : Act)
  /-- Thread `t` allocates page `p` for its theap of live heap `h`, from an
  arena or (`os`) straight from the OS, on slices `st .. st+n-1` with blocks
  of `bs` bytes. -/
  | init (t : Tid) (p : PageId) (h : HeapId) (os : Bool) (st n bs bo : Nat)
  /-- `mi_heap_destroy` begins: unlinks the heap and enters its exclusive
  destroy epoch. -/
  | delStart (d : Tid) (h : HeapId)
  /-- Detaches an active theap page (`mi_theap_detach_pages_for_heap_teardown`)
  or claims an abandoned page (`mi_heap_destroy_page`), for either an arena or
  an OS-backed page. -/
  | delClaim (d : Tid) (p : PageId)
  /-- Frees a claimed, unmapped (`mode = .abandoned`) page — arena or OS —
  together with all of its live blocks (`mi_heap_destroy_page`). -/
  | delDestroy (d : Tid) (p : PageId)
  /-- The walk is done: no live page (arena or OS) is left in the heap
  (`mi_heap_free`). -/
  | delFinish (d : Tid) (h : HeapId)
  deriving DecidableEq, Repr

structure HOut where
  s : HState
  race : Bool

def HState.withCore (s : HState) (s' : State) : HState :=
  { s' with heapOf := s.heapOf, heap := s.heap, os := s.os }

def hstep (c : Cfg) (ord : Orders) (s : HState) : HAct → Option HOut
  | .core a =>
    if allowed s a then
      (step c ord s.toState a).map fun o => ⟨s.withCore o.s, o.race⟩
    else none
  | .init t p h os st n bs bo =>
    if s.heap h = .live ∧ p < c.pages then
      (step c ord s.toState (.init t p st n bs bo)).map fun o =>
        ⟨{ s.withCore o.s with
            heapOf := upd s.heapOf p h, os := upd s.os p os }, o.race⟩
    else none
  | .delStart d h =>
    if h ≠ 0 ∧ s.heap h = .live ∧ d < c.threads ∧ quiescent c s h then
      some ⟨{ s with
        heap := upd s.heap h (.destroying d)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }, false⟩
    else none
  | .delClaim d p =>
    match s.heap (s.heapOf p) with
    | .destroying d' =>
      if d = d' ∧ s.mode p ≠ .dead ∧
          (s.holder p ≠ some d ∨ s.mode p = .theap d) then
        let o : Out := (⟨s.toState, false⟩ : Out).rmwTf (ord .claim) d p
        let o := match s.mode p with
          | .theap _ => ((o.touch d (.fields p)).map fun s => { s with mode := upd s.mode p .abandoned })
              |>.xwrite d p fun w => { w with tid := none }
          | _ => o
        some ⟨s.withCore { o.s with holder := upd o.s.holder p (some d) }, o.race⟩
      else none
    | _ => none
  | .delDestroy d p =>
    if s.heap (s.heapOf p) = .destroying d ∧ s.holder p = some d ∧ s.mode p = .abandoned then
      let js := sliceRange (s.area p).1 (s.area p).2
      let o : Out := (⟨s.toState, false⟩ : Out).touchAll d [.fields p, .hdr p]
      let o := o.rmwSlices (ord .pageFree) d js
      some ⟨s.withCore { o.s with
        mode := upd o.s.mode p .dead
        holder := upd o.s.holder p none
        user := upd o.s.user p (fun _ => none)
        anchor := upd o.s.anchor d (upd (o.s.anchor d) p none)
        sliceOwner := fun j => if j ∈ js then none else o.s.sliceOwner j
        pmap := fun j => if j ∈ sliceRange (s.area p).1 (s.preg p) then none else o.s.pmap j },
        o.race⟩
    else none
  | .delFinish d h =>
    match s.heap h with
    | .destroying d' =>
      if d = d' ∧ ((List.range c.pages).all fun p =>
          !(s.heapOf p == h) || s.mode p == .dead) then
        some ⟨{ s with heap := upd s.heap h .deleted }, false⟩
      else none
    | _ => none

end Rimalloc.Model
