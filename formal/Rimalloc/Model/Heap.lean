import Rimalloc.Model.Protocol

/-!
# Heaps: delete and destroy

mimalloc 3 has first-class heaps. Any thread can allocate in any heap
through a per-thread *theap*. `mi_heap_delete` moves the heap's pages to the
main heap; its blocks stay live. `mi_heap_destroy` frees the pages, and with
them every block still allocated in the heap. Both:

1. free the heap's theaps (`mi_heap_free_theaps`). This removes them from
   their threads' lists, but it leaves their pages as they are: still in the
   theap's queues, still with the theap thread's id and owned bit;
2. walk the heap's pages (`mi_heap_delete_page`, `src/arena.c`). For each
   page the walk sets the owned bit *without looking at the result*, takes
   the page out of the abandoned bitmap or out of its theap, and then frees
   it (empty pages, or every page when destroying) or moves it to the main
   heap as an abandoned page.

Taking a page whatever the owned bit says is only sound if nobody else can
be using the heap. The walk's own comment says: "we assume we are the only
thread running (with this heap)". This model states that precondition as
guards and shows it is enough (`Rimalloc.Proofs.Heap`). `lake exe explore`
shows that each part of it is needed:

* **Quiescent at the start (`delStart`).** No allocation or free in the heap
  is in progress: every abandoned page is unowned, and no thread is
  claiming one. And no OS page of the heap is live: the walk does not visit
  them, so one would be left behind in the freed heap. Every earlier access to the heap's pages happens before the
  delete. The model grants this hand-over to the deleting thread (its view
  sees the heap's pages); in a program it is the caller's synchronization,
  such as joining or signalling the threads that used the heap.
* **Nothing else touches the heap while it is deleted.** No thread allocates
  in it, claims its pages or frees its blocks. A thread whose theap was
  freed never touches that theap's pages again.
* **For destroy, nobody uses its blocks again.** For a delete, every later
  use of its blocks happens after the delete returns (`delFinish` hands the
  deleting thread's view to every thread). Without that, a thread that
  owned one of the heap's pages could read its own, stale id in the page's
  thread-id word and take the local free path on a page it no longer holds.

While a heap is deleted only the deleting thread acts on its pages, and only
through the steps of the walk (`allowed`). For a delete, the program may go
on reading and writing the heap's blocks, because the walk never touches
block memory. The model checks this.

Heap 0 is the main heap; it is never deleted. Heaps are never reused.
-/

namespace Rimalloc.Model

abbrev HeapId := Nat

inductive HeapState
  | live
  /-- Thread `d` is walking the heap; `destroy` frees its live blocks too. -/
  | deleting (d : Tid) (destroy : Bool)
  | deleted
  deriving DecidableEq, Repr, Hashable

@[simp] def HeapState.isDeleting : HeapState → Bool
  | .deleting _ _ => true
  | _ => false

/-- The state of the page protocol, plus which heap each page belongs to
(`page->heap`) and the state of each heap. -/
structure HState extends State where
  heapOf : PageId → HeapId
  heap : HeapId → HeapState
  /-- The page's memory came straight from the OS, not from an arena
  (`page->memid.memkind != MI_MEM_ARENA`): huge alignments, objects larger
  than an arena allows, or arena exhaustion. -/
  os : PageId → Bool
  /-- If a heap delete moved this page to the main heap, the heap it came
  from. While that heap's delete is still in progress (`deleting`), frees into
  the page remain forbidden by heap precondition 3, and former theap owners
  may still read their own stale id until `delFinish`. Ghost. -/
  movedFrom : PageId → Option HeapId

def HState.init : HState :=
  { State.init with
    heapOf := fun _ => 0
    heap := fun _ => .live
    os := fun _ => false
    movedFrom := fun _ => none }

/-- True when `p` was moved out of a heap whose delete has not yet finished. -/
def movedDeleting (s : HState) (p : PageId) : Bool :=
  match s.movedFrom p with
  | some h => (s.heap h).isDeleting
  | none => false

/-- Which steps of the page protocol a heap's state allows. Page
initialisation goes through `HAct.init`. An OS page is never put in an
abandoned bitmap (`_mi_arenas_page_abandon`). While a heap is deleted, only
the deleting thread acts on its pages, and only to take a page out of the
abandoned bitmap or to free an empty page. The program may still use the
heap's blocks unless the heap is destroyed. Once the walk moves a page to the
main heap (`delMove`), freeing its blocks remains forbidden until the delete
returns (`delFinish`); unrelated heaps (including the main heap's own pages)
are unaffected. -/
def allowed (s : HState) (a : Act) : Bool :=
  match a with
  | .init _ _ _ _ _ _ => false
  | .map _ p => !s.os p && allowedHeap s a
  | _ => allowedHeap s a
where
  allowedHeap (s : HState) (a : Act) : Bool :=
    match s.heap (s.heapOf a.page) with
    | .deleting d destroy =>
      match a with
      | .unmap t _ | .release t _ => t == d
      | .use _ _ _ | .handoff _ _ _ _ => !destroy
      | _ => false
    | _ =>
      if movedDeleting s a.page then
        match a with
        | .freeLocal _ _ _ _ | .push _ _ _ => false
        | _ => true
      else true

def Mode.isTheap : Mode → Bool
  | .theap _ => true
  | _ => false

/-- No allocation or free in heap `h` is in progress: each live page of `h`
is in a theap or unowned, and no thread is claiming it. And the heap has no
live OS page: the walk only visits arena pages (`_mi_heap_visit_blocks` walks
each arena's `pages` bitmap, and OS pages are listed only when the
`visit_abandoned` option is on), so an OS page would be left in the freed
heap. -/
def quiescent (c : Cfg) (s : HState) (h : HeapId) : Bool :=
  (List.range c.pages).all fun p =>
    !(s.heapOf p == h && s.mode p != .dead) ||
    (!s.os p && (s.holder p == none || (s.mode p).isTheap) &&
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
  /-- `mi_heap_delete` (`destroy = false`) or `mi_heap_destroy` begins, and
  frees the heap's theaps. -/
  | delStart (d : Tid) (h : HeapId) (destroy : Bool)
  /-- The walk sets the owned bit of an arena page, ignoring the result, and
  takes it out of its theap. For a page in the deleting thread's own theap,
  setting the bit changes nothing. -/
  | delClaim (d : Tid) (p : PageId)
  /-- Delete: move a claimed, unmapped page to the main heap. The walk then
  abandons it there (`map`, `unown`, …). -/
  | delMove (d : Tid) (p : PageId)
  /-- Destroy: free a claimed, unmapped page with its blocks. -/
  | delDestroy (d : Tid) (p : PageId)
  /-- The walk is done: no live arena page is left in the heap. -/
  | delFinish (d : Tid) (h : HeapId)
  deriving DecidableEq, Repr

structure HOut where
  s : HState
  race : Bool

def HState.withCore (s : HState) (s' : State) : HState :=
  { s' with heapOf := s.heapOf, heap := s.heap, os := s.os, movedFrom := s.movedFrom }

def hstep (c : Cfg) (ord : Orders) (s : HState) : HAct → Option HOut
  | .core a =>
    if allowed s a then
      (step c ord s.toState a).map fun o => ⟨s.withCore o.s, o.race⟩
    else none
  | .init t p h os st n bs bo =>
    if s.heap h = .live ∧ p < c.pages then
      (step c ord s.toState (.init t p st n bs bo)).map fun o =>
        ⟨{ s.withCore o.s with
            heapOf := upd s.heapOf p h, os := upd s.os p os,
            movedFrom := upd s.movedFrom p none }, o.race⟩
    else none
  | .delStart d h destroy =>
    if h ≠ 0 ∧ s.heap h = .live ∧ d < c.threads ∧ quiescent c s h then
      some ⟨{ s with
        heap := upd s.heap h (.deleting d destroy)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }, false⟩
    else none
  | .delClaim d p =>
    match s.heap (s.heapOf p) with
    | .deleting d' _ =>
      if d = d' ∧ s.mode p ≠ .dead ∧ s.os p = false ∧
          (s.holder p ≠ some d ∨ s.mode p = .theap d) then
        let o : Out := (⟨s.toState, false⟩ : Out).rmwTf (ord .claim) d p
        let o := match s.mode p with
          | .theap _ => ((o.touch d (.fields p)).map fun s => { s with mode := upd s.mode p .abandoned })
              |>.xwrite d p fun w => { w with tid := none }
          | _ => o
        some ⟨s.withCore { o.s with holder := upd o.s.holder p (some d) }, o.race⟩
      else none
    | _ => none
  | .delMove d p =>
    if s.heap (s.heapOf p) = .deleting d false ∧ s.holder p = some d ∧ s.mode p = .abandoned then
      let o : Out := (⟨s.toState, false⟩ : Out).touch d (.fields p)
      some ⟨{ s.withCore o.s with
        heapOf := upd s.heapOf p 0
        movedFrom := upd s.movedFrom p (some (s.heapOf p)) }, o.race⟩
    else none
  | .delDestroy d p =>
    if s.heap (s.heapOf p) = .deleting d true ∧ s.holder p = some d ∧ s.mode p = .abandoned then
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
    | .deleting d' _ =>
      if d = d' ∧ ((List.range c.pages).all fun p =>
          !(s.heapOf p == h) || s.mode p == .dead || s.os p) then
        some ⟨{ s with
          heap := upd s.heap h .deleted
          view := fun u => (s.view u).join (s.view d) }, false⟩
      else none
    | _ => none

end Rimalloc.Model
