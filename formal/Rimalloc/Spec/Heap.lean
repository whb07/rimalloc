/-!
# L0: the allocator contract

This is the contract every version of the allocator must keep, whatever its
data layout, fast paths or memory orderings. It knows nothing about pages,
free lists or threads: a heap is just the set of live allocations.

* `malloc` returns a fresh range of at least the requested size that is
  aligned and disjoint from every live allocation, or fails.
* `free` takes a live allocation and makes it dead. Freeing anything else is
  undefined behaviour of the *caller*, so the contract has no step for it.
* `realloc` is a free of the old allocation and a malloc of a new one, done
  as one step (the new one may reuse the old address). Block contents are not
  modelled.
* `freeMany` frees several live allocations at once (`mi_heap_destroy`
  frees every block of a page in one step).

A concurrent model refines this contract when each of its atomic steps is
either invisible here or exactly one contract step (`Refines`). For a model
whose steps are single atomic actions that is linearizability: every
operation takes effect at one step.
-/

namespace Rimalloc.Spec

/-- A live allocation: `size` usable bytes starting at `addr`. -/
structure Alloc where
  addr : Nat
  size : Nat
  deriving DecidableEq, Repr

/-- Two allocations do not overlap. -/
def Alloc.Disjoint (a b : Alloc) : Prop :=
  a.addr + a.size ≤ b.addr ∨ b.addr + b.size ≤ a.addr

theorem Alloc.Disjoint.symm {a b : Alloc} (h : a.Disjoint b) : b.Disjoint a := by
  unfold Alloc.Disjoint at *; omega

/-- The abstract heap: which allocations are live. -/
abbrev Heap := Alloc → Prop

/-- Well-formed heaps: allocations are non-empty and pairwise disjoint. -/
structure Heap.WF (h : Heap) : Prop where
  pos : ∀ a, h a → 0 < a.size
  disjoint : ∀ a b, h a → h b → a ≠ b → a.Disjoint b

/-- In a well-formed heap an address names at most one allocation, so
`usable_size` and `free` are well defined by address alone. -/
theorem Heap.WF.addr_unique {h : Heap} (wf : h.WF) {a b : Alloc}
    (ha : h a) (hb : h b) (e : a.addr = b.addr) : a = b := by
  apply Classical.byContradiction
  intro ne
  have d := wf.disjoint a b ha hb ne
  have pa := wf.pos a ha
  have pb := wf.pos b hb
  unfold Alloc.Disjoint at d
  omega

/-- The operations of the contract, with their results. -/
inductive Op
  | malloc (size align : Nat) (result : Option Alloc)
  | free (addr : Nat)
  | realloc (addr size : Nat) (result : Option Alloc)
  | freeMany (allocs : List Alloc)
  deriving Repr

/-- `Step h op h'`: what one operation may do to the heap. -/
inductive Step : Heap → Op → Heap → Prop
  | mallocOk {h h' : Heap} {size align : Nat} {a : Alloc} :
      size ≤ a.size → 0 < a.size → align ∣ a.addr →
      (∀ b, h b → a.Disjoint b) →
      (∀ x, h' x ↔ h x ∨ x = a) →
      Step h (.malloc size align (some a)) h'
  | mallocFail {h h' : Heap} {size align : Nat} :
      (∀ x, h' x ↔ h x) → Step h (.malloc size align none) h'
  | free {h h' : Heap} {a : Alloc} :
      h a → (∀ x, h' x ↔ h x ∧ x ≠ a) → Step h (.free a.addr) h'
  | reallocOk {h h' : Heap} {a r : Alloc} {size : Nat} :
      h a → size ≤ r.size → 0 < r.size →
      (∀ b, h b → b ≠ a → r.Disjoint b) →
      (∀ x, h' x ↔ (h x ∧ x ≠ a) ∨ x = r) →
      Step h (.realloc a.addr size (some r)) h'
  | reallocFail {h h' : Heap} {a : Alloc} {size : Nat} :
      h a → (∀ x, h' x ↔ h x) → Step h (.realloc a.addr size none) h'
  | freeMany {h h' : Heap} {as : List Alloc} :
      (∀ a ∈ as, h a) → (∀ x, h' x ↔ h x ∧ x ∉ as) → Step h (.freeMany as) h'

/-- Every contract step keeps the heap well formed. -/
theorem Step.wf {h h' : Heap} {op : Op} (s : Step h op h') (wf : h.WF) : h'.WF := by
  cases s with
  | mallocOk _ pos _ fresh e =>
    refine ⟨fun x hx => ?_, fun x y hx hy ne => ?_⟩
    · rcases (e x).1 hx with hx | rfl
      · exact wf.pos x hx
      · exact pos
    · rcases (e x).1 hx with hx | rfl <;> rcases (e y).1 hy with hy | rfl
      · exact wf.disjoint x y hx hy ne
      · exact (fresh x hx).symm
      · exact fresh y hy
      · exact absurd rfl ne
  | mallocFail e =>
    exact ⟨fun x hx => wf.pos x ((e x).1 hx),
      fun x y hx hy ne => wf.disjoint x y ((e x).1 hx) ((e y).1 hy) ne⟩
  | free _ e =>
    exact ⟨fun x hx => wf.pos x ((e x).1 hx).1,
      fun x y hx hy ne => wf.disjoint x y ((e x).1 hx).1 ((e y).1 hy).1 ne⟩
  | reallocOk _ _ pos fresh e =>
    refine ⟨fun x hx => ?_, fun x y hx hy ne => ?_⟩
    · rcases (e x).1 hx with hx | rfl
      · exact wf.pos x hx.1
      · exact pos
    · rcases (e x).1 hx with hx | rfl <;> rcases (e y).1 hy with hy | rfl
      · exact wf.disjoint x y hx.1 hy.1 ne
      · exact (fresh x hx.1 hx.2).symm
      · exact fresh y hy.1 hy.2
      · exact absurd rfl ne
  | reallocFail _ e =>
    exact ⟨fun x hx => wf.pos x ((e x).1 hx),
      fun x y hx hy ne => wf.disjoint x y ((e x).1 hx) ((e y).1 hy) ne⟩
  | freeMany _ e =>
    exact ⟨fun x hx => wf.pos x ((e x).1 hx).1,
      fun x y hx hy ne => wf.disjoint x y ((e x).1 hx).1 ((e y).1 hy).1 ne⟩

/-- A labelled transition system refines the contract through the
abstraction `abs` when each step either leaves the abstract heap unchanged
(`op l = none`) or is exactly the contract step `op l`. -/
def Refines {S L : Type} (step : S → L → S → Prop) (abs : S → Heap)
    (op : L → Option Op) : Prop :=
  ∀ s l s', step s l s' →
    match op l with
    | none => ∀ x, abs s' x ↔ abs s x
    | some o => Step (abs s) o (abs s')

end Rimalloc.Spec
