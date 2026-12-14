import Rimalloc.Proofs.Protocol
import Rimalloc.Proofs.Refine

/-!
# L2 refines L0: the concurrent allocator is linearizable

Pages live on runs of arena slices, chosen when the page is created and
freed when it is released; a later page of any block size may reuse any of
them. Block `i` of page `p` sits at `area.start * sliceSize + i * bsize`.
The contract's view of a state is the set of allocated blocks of live
pages. Then, from every reachable state, each step of the concurrent model
is exactly one contract step or invisible to the contract:

* `alloc` is a `malloc` that returns a block of the page;
* `freeLocal` and `push` are a `free` of the block (a remote free takes
  effect when it is pushed, not when the owner collects it);
* everything else (collecting, extending, abandoning, claiming, page
  allocation and release, …) leaves the contract's heap unchanged.

Since every operation takes effect at one atomic step, this is
linearizability with respect to `Rimalloc.Spec.Step`. That live
allocations never overlap is not assumed: it follows from the slice
invariant, since live pages hold disjoint slices.
-/

namespace Rimalloc.Proofs

open Rimalloc.Model Rimalloc.Spec

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-- Block `i` of page `p`, where the state places it. -/
def blockAt (c : Cfg) (s : State) (p : PageId) (i : Nat) : Alloc :=
  ⟨(s.area p).1 * c.sliceSize + i * s.bsize p, s.bsize p⟩

/-- The contract's view: allocated blocks of live pages. -/
def absL (c : Cfg) (s : State) : Heap :=
  fun x => ∃ p b, s.mode p ≠ .dead ∧ b ∈ (s.page p).allocated ∧ x = blockAt c s p b

/-- What each action is in the contract. -/
def Linearizes (c : Cfg) (s : State) : Act → State → Prop
  | .alloc _ p size align, s' =>
    ∃ b, Spec.Step (absL c s) (.malloc size align (some (blockAt c s p b))) (absL c s')
  | .freeLocal _ p b, s' => Spec.Step (absL c s) (.free (blockAt c s p b).addr) (absL c s')
  | .push _ p b, s' => Spec.Step (absL c s) (.free (blockAt c s p b).addr) (absL c s')
  | _, s' => ∀ x, absL c s' x ↔ absL c s x

theorem allocated_lt {p : PageId} {b : Nat} (inv : Inv c s) (nd : s.mode p ≠ .dead)
    (h : b ∈ (s.page p).allocated) : b < c.blocks := by
  obtain ⟨pinv, pres⟩ := (inv.page p).live nd
  exact pres ▸ pinv.allocated_lt h

/-- A block of a live page lies inside the page's slices. -/
theorem blockAt_inSlices (inv : Inv c s) {p : PageId} {i : Nat} (nd : s.mode p ≠ .dead)
    (hi : i < c.blocks) :
    (s.area p).1 * c.sliceSize ≤ (blockAt c s p i).addr ∧
    (blockAt c s p i).addr + (blockAt c s p i).size ≤ ((s.area p).1 + (s.area p).2) * c.sliceSize := by
  obtain ⟨-, -, fit, -, -⟩ := (inv.page p).geom nd
  have := Nat.mul_le_mul_right (s.bsize p) (show i + 1 ≤ c.blocks from hi)
  simp only [blockAt, Nat.succ_mul, Nat.add_mul] at *
  omega

/-- Two live pages hold disjoint runs of slices. -/
theorem slices_disjoint (inv : Inv c s) {p q : PageId} (hp : s.mode p ≠ .dead)
    (hq : s.mode q ≠ .dead) (ne : p ≠ q) :
    (s.area p).1 + (s.area p).2 ≤ (s.area q).1 ∨ (s.area q).1 + (s.area q).2 ≤ (s.area p).1 := by
  apply Classical.byContradiction
  intro hn
  obtain ⟨-, -, -, np, -⟩ := (inv.page p).geom hp
  obtain ⟨-, -, -, nq, -⟩ := (inv.page q).geom hq
  have j := max (s.area p).1 (s.area q).1
  have hjp : max (s.area p).1 (s.area q).1 ∈ sliceRange (s.area p).1 (s.area p).2 := by
    simp only [sliceRange, List.mem_range']; refine ⟨max (s.area p).1 (s.area q).1 - (s.area p).1, ?_, ?_⟩ <;> omega
  have hjq : max (s.area p).1 (s.area q).1 ∈ sliceRange (s.area q).1 (s.area q).2 := by
    simp only [sliceRange, List.mem_range']; refine ⟨max (s.area p).1 (s.area q).1 - (s.area q).1, ?_, ?_⟩ <;> omega
  have e1 := (inv.slice _).cover p hp hjp
  have e2 := (inv.slice _).cover q hq hjq
  rw [e1] at e2; cases e2; exact ne rfl

/-- Blocks of two different live pages, or two different blocks of one
page, do not overlap. -/
theorem block_disjoint (inv : Inv c s) {p q : PageId} {i j : Nat} (hp : s.mode p ≠ .dead)
    (hq : s.mode q ≠ .dead) (hi : i < c.blocks) (hj : j < c.blocks) (ne : p ≠ q ∨ i ≠ j) :
    (blockAt c s p i).Disjoint (blockAt c s q j) := by
  by_cases e : p = q
  · subst e
    obtain ⟨-, pos, -, -, -⟩ := (inv.page p).geom hp
    have g : Geometry := ⟨(s.area p).1 * c.sliceSize, s.bsize p, pos⟩
    have := (Geometry.block_disjoint ⟨(s.area p).1 * c.sliceSize, s.bsize p, pos⟩
      (ne.resolve_left (· rfl)))
    simpa [Geometry.block, blockAt] using this
  · have bi := blockAt_inSlices inv hp hi
    have bj := blockAt_inSlices inv hq hj
    unfold Alloc.Disjoint
    rcases slices_disjoint inv hp hq e with h | h
    · have := Nat.mul_le_mul_right c.sliceSize h; omega
    · have := Nat.mul_le_mul_right c.sliceSize h; omega

theorem block_ne (inv : Inv c s) {p q : PageId} {i j : Nat} (hp : s.mode p ≠ .dead)
    (hq : s.mode q ≠ .dead) (hi : i < c.blocks) (hj : j < c.blocks) (ne : p ≠ q ∨ i ≠ j) :
    blockAt c s p i ≠ blockAt c s q j := by
  intro e
  have d := block_disjoint inv hp hq hi hj ne
  rw [e] at d
  obtain ⟨-, pos, -, -, -⟩ := (inv.page q).geom hq
  simp [Alloc.Disjoint, blockAt] at d
  omega

/-- A step that keeps which blocks are allocated in live pages, and where
the live pages are, is invisible to the contract. -/
theorem stutter {s' : State}
    (h : ∀ p b, (s'.mode p ≠ .dead ∧ b ∈ (s'.page p).allocated) ↔
      (s.mode p ≠ .dead ∧ b ∈ (s.page p).allocated))
    (hg : ∀ p, s.mode p ≠ .dead → s'.area p = s.area p ∧ s'.bsize p = s.bsize p) :
    ∀ x, absL c s' x ↔ absL c s x := by
  intro x
  simp only [absL]
  constructor
  · rintro ⟨p, b, h1, h2, rfl⟩
    obtain ⟨n1, n2⟩ := (h p b).1 ⟨h1, h2⟩
    obtain ⟨g1, g2⟩ := hg p n1
    exact ⟨p, b, n1, n2, by simp [blockAt, g1, g2]⟩
  · rintro ⟨p, b, h1, h2, rfl⟩
    obtain ⟨g1, g2⟩ := hg p h1
    exact ⟨p, b, ((h p b).2 ⟨h1, h2⟩).1, ((h p b).2 ⟨h1, h2⟩).2, by simp [blockAt, g1, g2]⟩

/-- Removing block `b` of live page `p` from the allocated list is `free`. -/
theorem free_step (inv : Inv c s) {s' : State} {p : PageId} {b : Nat}
    (nd : s.mode p ≠ .dead) (hb : b ∈ (s.page p).allocated)
    (h : ∀ q i, (s'.mode q ≠ .dead ∧ i ∈ (s'.page q).allocated) ↔
      (s.mode q ≠ .dead ∧ i ∈ (s.page q).allocated ∧ (q ≠ p ∨ i ≠ b)))
    (hg : ∀ q, s.mode q ≠ .dead → s'.area q = s.area q ∧ s'.bsize q = s.bsize q) :
    Spec.Step (absL c s) (.free (blockAt c s p b).addr) (absL c s') := by
  refine Spec.Step.free ⟨p, b, nd, hb, rfl⟩ fun x => ?_
  have hblt := allocated_lt inv nd hb
  simp only [absL]
  constructor
  · rintro ⟨q, i, h1, h2, rfl⟩
    obtain ⟨n1, n2, n3⟩ := (h q i).1 ⟨h1, h2⟩
    obtain ⟨g1, g2⟩ := hg q n1
    have e : blockAt c s' q i = blockAt c s q i := by simp [blockAt, g1, g2]
    rw [e]
    exact ⟨⟨q, i, n1, n2, rfl⟩, block_ne inv n1 nd (allocated_lt inv n1 n2) hblt n3⟩
  · rintro ⟨⟨q, i, h1, h2, rfl⟩, ne⟩
    have : q ≠ p ∨ i ≠ b := by
      by_cases e : q = p
      · subst e; exact Or.inr fun e' => ne (e' ▸ rfl)
      · exact Or.inl e
    obtain ⟨g1, g2⟩ := hg q h1
    exact ⟨q, i, ((h q i).2 ⟨h1, h2, this⟩).1, ((h q i).2 ⟨h1, h2, this⟩).2,
      by simp [blockAt, g1, g2]⟩

/-- Only `init` places a page, and only a dead one; live pages stay put. -/
theorem step_geom (inv : Inv c s) {a : Act} (h : step c ord s a = some o) :
    ∀ p, s.mode p ≠ .dead → o.s.area p = s.area p ∧ o.s.bsize p = s.bsize p := by
  intro p hp
  cases a with
  | init t q st n bs =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨-, gb, -⟩ := g; cases h
      have : p ≠ q := by intro e; subst e; exact hp ((inv.page p).unborn gb).1
      step_simp; simp [this]
    · cases h
  | _ =>
    all_goals simp only [step] at h
    all_goals (repeat' split at h)
    all_goals first | (cases h; done) | (cases h; exact ⟨by step_simp, by step_simp⟩)

/-- Every step from a state satisfying the invariant is one contract step
(`alloc`, `freeLocal`, `push`) or invisible to the contract. -/
theorem linearizes_of_inv (inv : Model.Inv c s) {a : Act}
    (h : step c ord s a = some o) : Linearizes c s a o.s := by
  have hg := step_geom inv h
  cases a with
  | alloc t p size align =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gsz, gal1, gal2⟩ := g
      split at h
      · rename_i b pg heq
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_holder (inv.page p) gh
        obtain ⟨hb, rfl⟩ := Page.alloc_eq heq
        have hblt : b < c.blocks := pres ▸ pinv.free_lt hb
        obtain ⟨-, pos, -, -, -⟩ := (inv.page p).geom nd
        have hal : align ∣ (blockAt c s p b).addr :=
          Nat.dvd_add gal1 (Nat.dvd_trans gal2 (Nat.dvd_mul_left _ _))
        refine ⟨b, Spec.Step.mallocOk gsz pos hal ?_ ?_⟩
        · rintro x ⟨q, i, h1, h2, rfl⟩
          refine block_disjoint inv nd h1 hblt (allocated_lt inv h1 h2) ?_
          by_cases e : p = q
          · subst e; exact Or.inr fun e' => pinv.free_not_allocated hb (e' ▸ h2)
          · exact Or.inl e
        · intro x
          simp only [absL, blockAt, Out.map_s, Out.touchAll_page, Out.touchAll_mode,
            Out.touchAll_area, Out.touchAll_bsize, upd_apply]
          constructor
          · rintro ⟨q, i, h1, h2, rfl⟩
            by_cases e : q = p
            · subst e
              simp only [↓reduceIte, List.mem_cons] at h2
              rcases h2 with rfl | h2
              · exact Or.inr rfl
              · exact Or.inl ⟨q, i, h1, h2, rfl⟩
            · simp only [e, ↓reduceIte] at h2 h1; exact Or.inl ⟨q, i, h1, h2, rfl⟩
          · rintro (⟨q, i, h1, h2, rfl⟩ | rfl)
            · refine ⟨q, i, ?_, ?_, rfl⟩
              · by_cases e : q = p
                · subst e; simpa using nd
                · simpa [e] using h1
              · by_cases e : q = p
                · subst e; simp [h2]
                · simp [e, h2]
            · exact ⟨p, b, by simpa using nd, by simp, rfl⟩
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
        refine free_step inv nd hb (fun q i => ?_) (hg)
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
        refine free_step inv nd hb (fun q i => ?_) (hg)
        simp only [Out.map_s, Out.rmwTf_page, Out.rmwTf_mode, Out.touch_page, Out.touch_mode,
          upd_apply]
        by_cases e : q = p
        · subst e; simp [pinv.mem_erase_allocated] <;> grind
        · simp [e]
      · cases h
    · cases h
  | init t p st n bs =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gt, gb, -⟩ := g; cases h
      have gm := ((inv.page p).unborn gb).1
      refine stutter (fun q i => ?_) hg
      simp only [Out.map_s, Out.touchAll_page, Out.touchAll_mode, Out.checkAll_s,
        Out.rmwSlices_page, Out.rmwSlices_mode, upd_apply]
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
      refine stutter (fun q i => ?_) hg
      simp only [Out.map_s, Out.rmwSlices_page, Out.rmwSlices_mode, Out.touchAll_page,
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
         refine stutter (fun q i => ?_) hg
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
         refine stutter (fun q i => ?_) hg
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
theorem linearizes (hs : Sufficient ord) (hr : Reachable c ord s) {a : Act}
    (h : step c ord s a = some o) : Linearizes c s a o.s :=
  linearizes_of_inv (reachable_inv hs hr) h

/-- Live allocations are pairwise disjoint and non-empty. Note that this
only says the *set* of live allocations is well formed; that a block is
never handed out twice is `linearizes` (a `malloc` must return a block
disjoint from every live one). -/
theorem absL_wf_of_inv (inv : Model.Inv c s) : (absL c s).WF := by
  refine ⟨fun x ⟨p, b, nd, _, e⟩ => e ▸ ((inv.page p).geom nd).2.1,
    fun x y ⟨p, i, h1, h2, ex⟩ ⟨q, j, h3, h4, ey⟩ ne => ?_⟩
  subst ex ey
  refine block_disjoint inv h1 h3 (allocated_lt inv h1 h2) (allocated_lt inv h3 h4) ?_
  by_cases e : p = q
  · subst e; exact Or.inr fun e' => ne (e' ▸ rfl)
  · exact Or.inl e

theorem absL_wf (hs : Sufficient ord) (hr : Reachable c ord s) : (absL c s).WF :=
  absL_wf_of_inv (reachable_inv hs hr)

/-- The page map: the page holding the slice an address lies in
(`_mi_ptr_page`, which indexes the map by slice). -/
def pageOf (c : Cfg) (s : State) (a : Nat) : Option PageId := s.sliceOwner (a / c.sliceSize)

/-- **The page map is sound.** For every address inside a live
allocation, its start or an interior byte, the page map returns the
allocation's page. The map is the slice owners, set when a page is created
and cleared when it is freed. That the lookup's read happens after the
registration is `userView` of the invariant: a thread using a block has
seen the latest write of its page's header and page-map entries. -/
theorem pageMap_sound_of_inv (inv : Model.Inv c s) {p : PageId} {b : Nat}
    (nd : s.mode p ≠ .dead) (hb : b ∈ (s.page p).allocated) {a : Nat}
    (ha : (blockAt c s p b).addr ≤ a ∧ a < (blockAt c s p b).addr + (blockAt c s p b).size) :
    pageOf c s a = some p := by
  have hblt := allocated_lt inv nd hb
  obtain ⟨lo, hi⟩ := blockAt_inSlices inv nd hblt
  have zpos : 0 < c.sliceSize := by
    apply Nat.pos_of_ne_zero; intro z; simp [z] at hi; omega
  have h1 : (s.area p).1 ≤ a / c.sliceSize := (Nat.le_div_iff_mul_le zpos).2 (by omega)
  have h2 : a / c.sliceSize < (s.area p).1 + (s.area p).2 := (Nat.div_lt_iff_lt_mul zpos).2 (by omega)
  apply (inv.slice _).cover p nd
  simp only [sliceRange, List.mem_range']
  exact ⟨a / c.sliceSize - (s.area p).1, by omega, by omega⟩

theorem pageMap_sound (hs : Sufficient ord) (hr : Reachable c ord s) {p : PageId} {b : Nat}
    (nd : s.mode p ≠ .dead) (hb : b ∈ (s.page p).allocated) {a : Nat}
    (ha : (blockAt c s p b).addr ≤ a ∧ a < (blockAt c s p b).addr + (blockAt c s p b).size) :
    pageOf c s a = some p :=
  pageMap_sound_of_inv (reachable_inv hs hr) nd hb ha

end Rimalloc.Proofs
