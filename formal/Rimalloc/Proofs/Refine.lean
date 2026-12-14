import Rimalloc.Spec.Heap
import Rimalloc.Proofs.PageInv

/-!
# L1 refines L0: a page implements the contract

Give the page a geometry (where its blocks live). Then every owner operation
on a page that satisfies `Page.Inv` is either invisible to the contract
(collecting, moving lists, extending) or exactly one contract step:
allocation is `malloc`, and both local and remote frees are `free`. A remote
free takes effect when the block is pushed on `tf`, not when the owner later
collects it.
-/

namespace Rimalloc.Proofs

open Rimalloc.Model Rimalloc.Spec

/-- Where a page's blocks live: block `i` starts at `start + i * bsize`. -/
structure Geometry where
  start : Nat
  bsize : Nat
  pos : 0 < bsize

namespace Geometry

/-- Block `i` as an allocation. -/
def block (g : Geometry) (i : Nat) : Alloc := ⟨g.start + i * g.bsize, g.bsize⟩

theorem block_lt (g : Geometry) {i j : Nat} (h : i < j) :
    (g.block i).addr + (g.block i).size ≤ (g.block j).addr := by
  have := Nat.mul_le_mul_right g.bsize (show i + 1 ≤ j from h)
  simp only [block, Nat.succ_mul] at *
  omega

theorem block_disjoint (g : Geometry) {i j : Nat} (ne : i ≠ j) :
    (g.block i).Disjoint (g.block j) := by
  rcases Nat.lt_or_gt_of_ne ne with h | h
  · exact Or.inl (g.block_lt h)
  · exact Or.inr (g.block_lt h)

theorem block_inj (g : Geometry) {i j : Nat} (e : g.block i = g.block j) : i = j := by
  apply Classical.byContradiction
  intro ne
  have d := g.block_disjoint ne
  rw [e] at d
  have := g.pos
  simp [Alloc.Disjoint, block] at d
  omega

/-- Blocks below `reserved` stay inside the page area. -/
theorem block_inBounds (g : Geometry) {i r : Nat} (h : i < r) :
    (g.block i).addr + (g.block i).size ≤ g.start + r * g.bsize := by
  have := Nat.mul_le_mul_right g.bsize (show i + 1 ≤ r from h)
  simp only [block, Nat.succ_mul] at *
  omega

theorem block_aligned (g : Geometry) {a i : Nat} (hs : a ∣ g.start) (hb : a ∣ g.bsize) :
    a ∣ (g.block i).addr :=
  Nat.dvd_add hs (Nat.dvd_trans hb (Nat.dvd_mul_left _ _))

end Geometry

/-- The owner operations of L1, as labels. `alloc` names the block it returns. -/
inductive Label
  | alloc (size align b : Nat)
  | freeLocal (b : Nat)
  | pushTF (b : Nat)
  | collectFrom (n : Nat)
  | moveLocal
  | extend (n : Nat)

/-- One L1 step, from a page that satisfies the invariant. A request fits
the page when its size is at most the block size and its alignment divides
both the page start and the block size. -/
def Step (g : Geometry) (p : Page) : Label → Page → Prop
  | .alloc size align b, p' =>
      p.Inv ∧ size ≤ g.bsize ∧ align ∣ g.start ∧ align ∣ g.bsize ∧ p.alloc = some (b, p')
  | .freeLocal b, p' => p.Inv ∧ p.freeLocal b = some p'
  | .pushTF b, p' => p.Inv ∧ p.pushTF b = some p'
  | .collectFrom n, p' => p.Inv ∧ p' = p.collectFrom n
  | .moveLocal, p' => p.Inv ∧ p' = p.moveLocal
  | .extend n, p' => p.Inv ∧ p.extend n = some p'

/-- The contract's view of a page: its allocated blocks. -/
def abs (g : Geometry) (p : Page) : Heap := fun x => ∃ i ∈ p.allocated, x = g.block i

/-- Which contract operation each label is. -/
def op (g : Geometry) : Label → Option Op
  | .alloc size align b => some (.malloc size align (some (g.block b)))
  | .freeLocal b => some (.free (g.block b).addr)
  | .pushTF b => some (.free (g.block b).addr)
  | _ => none

/-- The live allocations of a page are well formed. -/
theorem abs_wf (g : Geometry) (p : Page) : (abs g p).WF := by
  refine ⟨fun x ⟨i, _, e⟩ => e ▸ g.pos, fun x y ⟨i, _, ex⟩ ⟨j, _, ey⟩ ne => ?_⟩
  subst ex ey
  exact g.block_disjoint fun e => ne (e ▸ rfl)

theorem free_abs (g : Geometry) {p : Page} (inv : p.Inv) (b : Nat) :
    ∀ x, abs g { p with allocated := p.allocated.erase b } x ↔ abs g p x ∧ x ≠ g.block b := by
  intro x
  simp only [abs]
  constructor
  · rintro ⟨i, hi, rfl⟩
    rw [inv.mem_erase_allocated] at hi
    exact ⟨⟨i, hi.1, rfl⟩, fun e => hi.2 (g.block_inj e)⟩
  · rintro ⟨⟨i, hi, rfl⟩, ne⟩
    exact ⟨i, inv.mem_erase_allocated.2 ⟨hi, fun e => ne (e ▸ rfl)⟩, rfl⟩

/-- **L1 refines L0.** -/
theorem refines (g : Geometry) : Refines (Step g) (abs g) (op g) := by
  intro p l p' st
  cases l with
  | alloc size align b =>
    obtain ⟨inv, hs, ha1, ha2, h⟩ := st
    unfold Page.alloc at h
    split at h
    · cases h
    · rename_i rest hf
      cases h
      have hb : b ∈ p.free := by simp [hf]
      refine Step.mallocOk hs g.pos (g.block_aligned ha1 ha2) ?_ ?_
      · rintro x ⟨j, hj, rfl⟩
        exact g.block_disjoint fun e => inv.free_not_allocated hb (e ▸ hj)
      · intro x
        simp only [abs, List.mem_cons]
        constructor
        · rintro ⟨i, hi | hi, rfl⟩
          · exact Or.inr (hi ▸ rfl)
          · exact Or.inl ⟨i, hi, rfl⟩
        · rintro (⟨i, hi, rfl⟩ | rfl)
          · exact ⟨i, Or.inr hi, rfl⟩
          · exact ⟨b, Or.inl rfl, rfl⟩
  | freeLocal b =>
    obtain ⟨inv, h⟩ := st
    unfold Page.freeLocal at h
    split at h
    · rename_i hb
      cases h
      exact Step.free ⟨b, hb, rfl⟩ (free_abs g inv b)
    · cases h
  | pushTF b =>
    obtain ⟨inv, h⟩ := st
    unfold Page.pushTF at h
    split at h
    · rename_i hb
      cases h
      exact Step.free ⟨b, hb, rfl⟩ (free_abs g inv b)
    · cases h
  | collectFrom n =>
    obtain ⟨_, rfl⟩ := st
    intro x; exact Iff.rfl
  | moveLocal =>
    obtain ⟨_, rfl⟩ := st
    intro x; exact Iff.rfl
  | extend n =>
    obtain ⟨_, h⟩ := st
    unfold Page.extend at h
    split at h
    · cases h; intro x; exact Iff.rfl
    · cases h

/-- Every allocated block lies inside the page area. -/
theorem allocated_inBounds (g : Geometry) {p : Page} (inv : p.Inv) {i : Nat}
    (hi : i ∈ p.allocated) :
    (g.block i).addr + (g.block i).size ≤ g.start + p.reserved * g.bsize :=
  g.block_inBounds (Nat.lt_of_lt_of_le (inv.lt_capacity (Page.mem_blocks_of_allocated hi)) inv.cap)

end Rimalloc.Proofs
