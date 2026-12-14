import Rimalloc.Model.Page

/-!
# The block-partition invariant holds for every page operation

Each owner operation of L1 keeps `Page.Inv`: no block is lost, duplicated
(a double free in the free lists) or invented, and `used` stays exact.
-/

namespace Rimalloc.Model.Page

open List

theorem count_range'_one (a s n : Nat) :
    (List.range' s n).count a = if s ≤ a ∧ a < s + n then 1 else 0 := by
  rw [List.count_range' (by decide)]
  by_cases h : s ≤ a ∧ a < s + n
  · simp only [h, and_self, ite_true]
    split
    · rfl
    · rename_i hn; exact absurd ⟨a - s, by omega, by omega⟩ hn
  · simp only [h, ite_false]
    split
    · rename_i hn; obtain ⟨i, hi, rfl⟩ := hn; omega
    · rfl

/-- The partition carries over when the counts of all blocks are unchanged. -/
theorem part_of_count_eq {p p' : Page} (inv : p.Inv) (hc : p'.capacity = p.capacity)
    (h : ∀ i, p'.blocks.count i = p.blocks.count i) :
    ∀ i, p'.blocks.count i = if i < p'.capacity then 1 else 0 := by
  intro i; rw [h, hc, inv.part]

theorem inv_empty (r : Nat) : (empty r).Inv :=
  ⟨by simp [empty, blocks], by simp [empty], by simp [empty]⟩

theorem inv_alloc {p p' : Page} {b : Nat} (h : p.alloc = some (b, p')) (inv : p.Inv) :
    p'.Inv := by
  unfold alloc at h
  split at h
  · cases h
  · rename_i rest hf
    cases h
    refine ⟨fun i => ?_, ?_, inv.cap⟩
    · have := inv.part i
      simp only [blocks, hf, count_append, count_cons] at this ⊢
      omega
    · have := inv.used; simp; omega

theorem inv_freeLocal {p p' : Page} {b : Nat} (h : p.freeLocal b = some p') (inv : p.Inv) :
    p'.Inv := by
  unfold freeLocal at h
  split at h
  · rename_i hb
    cases h
    have hc := (List.count_pos_iff (a := b) (l := p.allocated)).2 hb
    refine ⟨fun i => ?_, ?_, inv.cap⟩
    · have := inv.part i
      simp only [blocks, count_append, count_cons, count_erase] at this ⊢
      by_cases e : b = i
      · subst e; simp at this ⊢; omega
      · simp [e] at this ⊢; omega
    · have := inv.used
      have := List.length_erase_of_mem hb
      have : 0 < p.allocated.length := List.length_pos_of_mem hb
      simp; omega
  · cases h

theorem inv_pushTF {p p' : Page} {b : Nat} (h : p.pushTF b = some p') (inv : p.Inv) :
    p'.Inv := by
  unfold pushTF at h
  split at h
  · rename_i hb
    cases h
    have hc := (List.count_pos_iff (a := b) (l := p.allocated)).2 hb
    refine ⟨fun i => ?_, ?_, inv.cap⟩
    · have := inv.part i
      simp only [blocks, count_append, count_cons, count_erase] at this ⊢
      by_cases e : b = i
      · subst e; simp at this ⊢; omega
      · simp [e] at this ⊢; omega
    · have := inv.used
      have := List.length_erase_of_mem hb
      have : 0 < p.allocated.length := List.length_pos_of_mem hb
      simp; omega
  · cases h

theorem inv_collectFrom (n : Nat) {p : Page} (inv : p.Inv) : (p.collectFrom n).Inv := by
  refine ⟨part_of_count_eq inv rfl fun i => ?_, ?_, inv.cap⟩
  · have e := congrArg (List.count i) (List.take_append_drop n p.tf)
    simp only [blocks, collectFrom, count_append] at e ⊢
    omega
  · have := inv.used
    have e := congrArg List.length (List.take_append_drop n p.tf)
    simp only [collectFrom, List.length_append] at e ⊢
    omega

theorem inv_moveLocal {p : Page} (inv : p.Inv) : p.moveLocal.Inv := by
  refine ⟨part_of_count_eq inv rfl fun i => ?_, inv.used, inv.cap⟩
  simp only [blocks, moveLocal, count_append, count_nil]
  omega

theorem inv_extend {p p' : Page} {n : Nat} (h : p.extend n = some p') (inv : p.Inv) :
    p'.Inv := by
  unfold extend at h
  split at h
  · rename_i hc
    cases h
    refine ⟨fun i => ?_, inv.used, hc⟩
    have := inv.part i
    simp only [blocks, count_append, count_range'_one] at this ⊢
    split <;> split at this <;> split <;> omega
  · cases h

/-! ## Consequences of the invariant -/

theorem Inv.count_le_one {p : Page} (inv : p.Inv) (i : Nat) : p.blocks.count i ≤ 1 := by
  have := inv.part i; split at this <;> omega

/-- Every block in a list is below `capacity`, hence below `reserved`. -/
theorem Inv.lt_capacity {p : Page} (inv : p.Inv) {i : Nat} (h : i ∈ p.blocks) :
    i < p.capacity := by
  have hc := (List.count_pos_iff (a := i)).2 h
  have := inv.part i
  split at this
  · assumption
  · omega

theorem mem_blocks_of_allocated {p : Page} {i : Nat} (h : i ∈ p.allocated) : i ∈ p.blocks := by
  simp [blocks, h]

theorem mem_blocks_of_free {p : Page} {i : Nat} (h : i ∈ p.free) : i ∈ p.blocks := by
  simp [blocks, h]

theorem mem_blocks_of_tf {p : Page} {i : Nat} (h : i ∈ p.tf) : i ∈ p.blocks := by
  simp [blocks, h]

theorem mem_blocks_of_localFree {p : Page} {i : Nat} (h : i ∈ p.localFree) : i ∈ p.blocks := by
  simp [blocks, h]

/-- A block on `free` is not allocated: allocation never hands out a live block. -/
theorem Inv.free_not_allocated {p : Page} (inv : p.Inv) {i : Nat}
    (hf : i ∈ p.free) (ha : i ∈ p.allocated) : False := by
  have h1 := (List.count_pos_iff (a := i)).2 hf
  have h2 := (List.count_pos_iff (a := i)).2 ha
  have := inv.count_le_one i
  simp only [blocks, count_append] at this
  omega

/-- No block is allocated twice. -/
theorem Inv.allocated_count {p : Page} (inv : p.Inv) (i : Nat) : p.allocated.count i ≤ 1 := by
  have := inv.count_le_one i
  simp only [blocks, count_append] at this
  omega

/-- The allocated list has no duplicates, so erasing `b` removes exactly `b`. -/
theorem Inv.mem_erase_allocated {p : Page} (inv : p.Inv) {b x : Nat} :
    x ∈ p.allocated.erase b ↔ x ∈ p.allocated ∧ x ≠ b := by
  constructor
  · intro h
    have h1 := (List.count_pos_iff (a := x)).2 h
    rw [List.count_erase] at h1
    have mem : x ∈ p.allocated := (List.count_pos_iff).1 (by omega)
    refine ⟨mem, fun e => ?_⟩
    subst e
    have := inv.allocated_count x
    simp at h1; omega
  · rintro ⟨h, ne⟩
    exact (List.mem_erase_of_ne ne).2 h

/-- An empty page (`used = 0`) holds no allocated block and nothing on `tf`. -/
theorem Inv.used_zero {p : Page} (inv : p.Inv) (h : p.used = 0) :
    p.allocated = [] ∧ p.tf = [] := by
  have := inv.used
  constructor <;> apply List.eq_nil_of_length_eq_zero <;> omega

end Rimalloc.Model.Page
