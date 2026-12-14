import Rimalloc.Proofs.Protocol
import Rimalloc.Proofs.Refine

/-!
# L2 refines L0: the concurrent allocator is linearizable

Give every page an area (`Layout`), with areas of different pages disjoint.
The contract's view of a state is the set of allocated blocks of live
pages. Then, from every reachable state, each step of the concurrent model
is exactly one contract step or invisible to the contract:

* `alloc` is a `malloc` that returns a block of the page;
* `freeLocal` and `push` are a `free` of the block (a remote free takes
  effect when it is pushed, not when the owner collects it);
* everything else (collecting, extending, abandoning, claiming, page
  allocation and release, …) leaves the contract's heap unchanged.

Since every operation takes effect at one atomic step, this is
linearizability with respect to `Rimalloc.Spec.Step`, and with
`Spec.Step.wf` every reachable heap is well formed: live allocations never
overlap.
-/

namespace Rimalloc.Proofs

open Rimalloc.Model Rimalloc.Spec

/-- Where the pages live: page `p`'s `blocks` blocks start at
`(geom p).start`, and the areas of different pages do not overlap. -/
structure Layout (c : Cfg) where
  geom : PageId → Geometry
  disjoint : ∀ p q, p ≠ q →
    (geom p).start + c.blocks * (geom p).bsize ≤ (geom q).start ∨
    (geom q).start + c.blocks * (geom q).bsize ≤ (geom p).start

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-- The contract's view: allocated blocks of live pages. -/
def absL (L : Layout c) (s : State) : Heap :=
  fun x => ∃ p b, s.mode p ≠ .dead ∧ b ∈ (s.page p).allocated ∧ x = (L.geom p).block b

/-- What each action is in the contract. -/
def Linearizes (L : Layout c) (s : State) : Act → State → Prop
  | .alloc _ p, s' =>
    ∃ b, Spec.Step (absL L s) (.malloc (L.geom p).bsize 1 (some ((L.geom p).block b))) (absL L s')
  | .freeLocal _ p b, s' => Spec.Step (absL L s) (.free ((L.geom p).block b).addr) (absL L s')
  | .push _ p b, s' => Spec.Step (absL L s) (.free ((L.geom p).block b).addr) (absL L s')
  | _, s' => ∀ x, absL L s' x ↔ absL L s x

/-- Blocks of two different live pages, or two different blocks of one
page, do not overlap. -/
theorem Layout.block_disjoint (L : Layout c) {p q : PageId} {i j : Nat}
    (hi : i < c.blocks) (hj : j < c.blocks) (ne : p ≠ q ∨ i ≠ j) :
    ((L.geom p).block i).Disjoint ((L.geom q).block j) := by
  by_cases e : p = q
  · subst e
    exact (L.geom p).block_disjoint (ne.resolve_left (· rfl))
  · have bi := (L.geom p).block_inBounds hi
    have bj := (L.geom q).block_inBounds hj
    have si : (L.geom p).start ≤ ((L.geom p).block i).addr := by simp [Geometry.block]
    have sj : (L.geom q).start ≤ ((L.geom q).block j).addr := by simp [Geometry.block]
    unfold Alloc.Disjoint
    rcases L.disjoint p q e with h | h <;> omega

theorem Layout.block_ne (L : Layout c) {p q : PageId} {i j : Nat}
    (hi : i < c.blocks) (hj : j < c.blocks) (ne : p ≠ q ∨ i ≠ j) :
    (L.geom p).block i ≠ (L.geom q).block j := by
  intro e
  have d := L.block_disjoint hi hj ne
  rw [e] at d
  have := (L.geom q).pos
  simp [Alloc.Disjoint, Geometry.block] at d
  omega

/-- The live allocation at a page and block is unique. -/
theorem Layout.block_inj (L : Layout c) {p q : PageId} {i j : Nat}
    (hi : i < c.blocks) (hj : j < c.blocks) (e : (L.geom p).block i = (L.geom q).block j) :
    p = q ∧ i = j := by
  by_cases hp : p = q
  · by_cases hij : i = j
    · exact ⟨hp, hij⟩
    · exact absurd e (L.block_ne hi hj (Or.inr hij))
  · exact absurd e (L.block_ne hi hj (Or.inl hp))

theorem allocated_lt {p : PageId} {b : Nat} (inv : Inv c s) (nd : s.mode p ≠ .dead)
    (h : b ∈ (s.page p).allocated) : b < c.blocks := by
  obtain ⟨pinv, pres⟩ := (inv.page p).live nd
  exact pres ▸ pinv.allocated_lt h

theorem stutter (L : Layout c) {s' : State}
    (h : ∀ p b, (s'.mode p ≠ .dead ∧ b ∈ (s'.page p).allocated) ↔
      (s.mode p ≠ .dead ∧ b ∈ (s.page p).allocated)) :
    ∀ x, absL L s' x ↔ absL L s x := by
  intro x
  simp only [absL]
  constructor
  · rintro ⟨p, b, h1, h2, rfl⟩; exact ⟨p, b, ((h p b).1 ⟨h1, h2⟩).1, ((h p b).1 ⟨h1, h2⟩).2, rfl⟩
  · rintro ⟨p, b, h1, h2, rfl⟩; exact ⟨p, b, ((h p b).2 ⟨h1, h2⟩).1, ((h p b).2 ⟨h1, h2⟩).2, rfl⟩

/-- Removing block `b` of live page `p` from the allocated list is `free`. -/
theorem free_step (L : Layout c) (inv : Inv c s) {s' : State} {p : PageId} {b : Nat}
    (nd : s.mode p ≠ .dead) (hb : b ∈ (s.page p).allocated)
    (h : ∀ q i, (s'.mode q ≠ .dead ∧ i ∈ (s'.page q).allocated) ↔
      (s.mode q ≠ .dead ∧ i ∈ (s.page q).allocated ∧ (q ≠ p ∨ i ≠ b))) :
    Spec.Step (absL L s) (.free ((L.geom p).block b).addr) (absL L s') := by
  refine Spec.Step.free ⟨p, b, nd, hb, rfl⟩ fun x => ?_
  have hblt := allocated_lt inv nd hb
  simp only [absL]
  constructor
  · rintro ⟨q, i, h1, h2, rfl⟩
    obtain ⟨n1, n2, n3⟩ := (h q i).1 ⟨h1, h2⟩
    exact ⟨⟨q, i, n1, n2, rfl⟩, L.block_ne (allocated_lt inv n1 n2) hblt n3⟩
  · rintro ⟨⟨q, i, h1, h2, rfl⟩, ne⟩
    have : q ≠ p ∨ i ≠ b := by
      by_cases e : q = p
      · subst e; exact Or.inr fun e' => ne (e' ▸ rfl)
      · exact Or.inl e
    exact ⟨q, i, ((h q i).2 ⟨h1, h2, this⟩).1, ((h q i).2 ⟨h1, h2, this⟩).2, rfl⟩

/-- Every step from a state satisfying the invariant is one contract step
(`alloc`, `freeLocal`, `push`) or invisible to the contract. -/
theorem linearizes_of_inv (L : Layout c) (inv : Model.Inv c s) {a : Act}
    (h : step c ord s a = some o) : Linearizes L s a o.s := by
  cases a with
  | alloc t p =>
    simp only [step] at h
    split at h
    · rename_i gh
      split at h
      · rename_i b pg heq
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_holder (inv.page p) gh
        obtain ⟨hb, rfl⟩ := Page.alloc_eq heq
        have hblt : b < c.blocks := pres ▸ pinv.free_lt hb
        refine ⟨b, Spec.Step.mallocOk (Nat.le_refl _) (L.geom p).pos (Nat.one_dvd _) ?_ ?_⟩
        · rintro x ⟨q, i, h1, h2, rfl⟩
          refine L.block_disjoint hblt (allocated_lt inv h1 h2) ?_
          by_cases e : p = q
          · subst e; exact Or.inr fun e' => pinv.free_not_allocated hb (e' ▸ h2)
          · exact Or.inl e
        · intro x
          simp only [absL, Out.map_s, Out.touchAll_page, Out.touchAll_mode, upd_apply]
          constructor
          · rintro ⟨q, i, h1, h2, rfl⟩
            by_cases e : q = p
            · subst e
              simp only [↓reduceIte, List.mem_cons] at h2
              rcases h2 with rfl | h2
              · exact Or.inr rfl
              · exact Or.inl ⟨q, i, h1, h2, rfl⟩
            · simp only [e, ↓reduceIte] at h2; exact Or.inl ⟨q, i, h1, h2, rfl⟩
          · rintro (⟨q, i, h1, h2, rfl⟩ | rfl)
            · refine ⟨q, i, h1, ?_, rfl⟩
              by_cases e : q = p
              · subst e; simp [h2]
              · simp [e, h2]
            · exact ⟨p, b, nd, by simp, rfl⟩
      · cases h
    · cases h
  | freeLocal t p b =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gu⟩ := g
      split at h
      · rename_i pg heq
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_holder (inv.page p) gh
        obtain ⟨hb, rfl⟩ := Page.freeLocal_eq heq
        refine free_step L inv nd hb fun q i => ?_
        simp only [Out.map_s, Out.touchAll_page, Out.touchAll_mode, upd_apply]
        by_cases e : q = p
        · subst e; simp [pinv.mem_erase_allocated] <;> grind
        · simp [e]
      · cases h
    · cases h
  | push t p b =>
    simp only [step] at h
    split at h
    · rename_i gu
      split at h
      · rename_i pg heq
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_user (inv.page p) gu
        obtain ⟨hb, rfl⟩ := Page.pushTF_eq heq
        refine free_step L inv nd hb fun q i => ?_
        simp only [Out.map_s, Out.rmwTf_page, Out.rmwTf_mode, Out.touch_page, Out.touch_mode,
          upd_apply]
        by_cases e : q = p
        · subst e; simp [pinv.mem_erase_allocated] <;> grind
        · simp [e]
      · cases h
    · cases h
  | init t p =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gt, gm⟩ := g; cases h
      refine stutter L fun q i => ?_
      simp only [Out.map_s, Out.touchAll_page, Out.touchAll_mode, Out.checkAll_s,
        Out.rmwArena_page, Out.rmwArena_mode, upd_apply]
      by_cases e : q = p
      · subst e; simp [gm, Page.empty]
      · simp [e]
    · cases h
  | release t p =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gm, gu⟩ := g; cases h
      obtain ⟨nd, pinv, pres⟩ := live_of_holder (inv.page p) gh
      have ha0 := (pinv.used_zero gu).1
      refine stutter L fun q i => ?_
      simp only [Out.map_s, Out.rmwArena_page, Out.rmwArena_mode, Out.touchAll_page,
        Out.touchAll_mode, upd_apply]
      by_cases e : q = p
      · subst e; simp [ha0]
      · simp [e]
    · cases h
  | collect t p | collectPartly t p | moveLocal t p | extend t p _ =>
    simp only [step] at h
    repeat' split at h
    all_goals first
      | cases h; done
      | (cases h
         refine stutter L fun q i => ?_
         simp only [Out.map_s, Out.touchAll_page, Out.touchAll_mode, Out.rmwTf_page,
           Out.rmwTf_mode, upd_apply]
         by_cases e : q = p
         · subst e
           simp only [↓reduceIte, Page.collectFrom_allocated, Page.moveLocal_allocated]
           try (rename_i heq; obtain ⟨_, rfl⟩ := Page.extend_eq heq)
           try simp
         · simp [e])
  | abandon t p | map t p | unmap t p | reclaim t p | unown t p | find t p | claim t p
    | rearm t p | use t p _ | handoff t _ p _ =>
    simp only [step] at h
    repeat' split at h
    all_goals first
      | cases h; done
      | (cases h
         refine stutter L fun q i => ?_
         have c1 := (inv.page q).claimer
         have c2 := (inv.page q).deadHolder
         simp only [Claiming] at c1
         simp only [Out.map_s, Out.touch_page, Out.touch_mode, Out.rmwBit_page, Out.rmwBit_mode,
           Out.rmwTf_page, Out.rmwTf_mode, upd_apply]
         all_goals by_cases e : q = p
         all_goals first
           | (simp [e]; done)
           | (subst e; grind))

/-- **Linearizability.** From a reachable state, every step is one contract
step (`alloc`, `freeLocal`, `push`) or invisible to the contract. -/
theorem linearizes (L : Layout c) (hs : Sufficient ord) (hr : Reachable c ord s) {a : Act}
    (h : step c ord s a = some o) : Linearizes L s a o.s :=
  linearizes_of_inv L (reachable_inv hs hr) h

/-- Every reachable state's live allocations are pairwise disjoint and
non-empty. -/
theorem absL_wf_of_inv (L : Layout c) (inv : Model.Inv c s) : (absL L s).WF := by
  refine ⟨fun x ⟨p, b, _, _, e⟩ => e ▸ (L.geom p).pos, fun x y ⟨p, i, h1, h2, ex⟩ ⟨q, j, h3, h4, ey⟩ ne => ?_⟩
  subst ex ey
  refine L.block_disjoint (allocated_lt inv h1 h2) (allocated_lt inv h3 h4) ?_
  by_cases e : p = q
  · subst e; exact Or.inr fun e' => ne (e' ▸ rfl)
  · exact Or.inl e

theorem absL_wf (L : Layout c) (hs : Sufficient ord) (hr : Reachable c ord s) :
    (absL L s).WF :=
  absL_wf_of_inv L (reachable_inv hs hr)

end Rimalloc.Proofs

namespace Rimalloc.Proofs

open Rimalloc.Model Rimalloc.Spec

variable {c : Cfg} {ord : Orders} {s : State}

/-- The area of page `q` contains address `a`. -/
def Layout.InArea (L : Layout c) (q : PageId) (a : Nat) : Prop :=
  (L.geom q).start ≤ a ∧ a < (L.geom q).start + c.blocks * (L.geom q).bsize

/-- **The page map is sound.** Any address inside a live allocation, its
start or an interior byte, lies in the area of the allocation's page and of
no other page. So a page map that maps each registered page's area to the
page returns the right page for every pointer a program may free. That
the lookup's read happens after the registration is `userView` of the
invariant: the thread using a block has seen the latest write of its
page's header and page-map entries. -/
theorem pageMap_sound (L : Layout c) (hs : Sufficient ord) (hr : Reachable c ord s)
    {p : PageId} {b : Nat} (nd : s.mode p ≠ .dead) (hb : b ∈ (s.page p).allocated)
    {a : Nat} (ha : ((L.geom p).block b).addr ≤ a ∧ a < ((L.geom p).block b).addr + (L.geom p).bsize) :
    L.InArea p a ∧ ∀ q, L.InArea q a → q = p := by
  have inv := reachable_inv hs hr
  have hblt := allocated_lt inv nd hb
  have bi := (L.geom p).block_inBounds hblt
  have sp : (L.geom p).start ≤ ((L.geom p).block b).addr := by simp [Geometry.block]
  simp only [Geometry.block] at bi sp ha
  refine ⟨⟨by omega, by omega⟩, fun q hq => ?_⟩
  apply Classical.byContradiction
  intro ne
  unfold Layout.InArea at hq
  rcases L.disjoint p q (Ne.symm ne) with h | h <;> omega

end Rimalloc.Proofs
