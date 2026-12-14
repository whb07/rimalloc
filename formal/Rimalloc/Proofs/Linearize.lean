import Rimalloc.Proofs.ThreadId
import Rimalloc.Proofs.Refine

/-!
# L2 refines L0: the concurrent allocator is linearizable

Pages live on runs of arena slices, chosen when the page is created and
freed when it is released; a later page of any block size may reuse any of
them. Block `i` of page `p` sits at `area.start * sliceSize + boff + i *
bsize`, and the program's pointer for it is `uadj` bytes in (an
over-aligned allocation). The contract's view of a state is, for each
allocated block of a live page, the memory from that pointer to the end of
the block. Then, from every reachable state, each step of the concurrent model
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
  ⟨(s.area p).1 * c.sliceSize + s.boff p + i * s.bsize p, s.bsize p⟩

/-- What the program was given for block `i`: from the pointer handed out,
`uadj` bytes into the block, to the end of the block. -/
def userAt (c : Cfg) (s : State) (p : PageId) (i : Nat) : Alloc :=
  ⟨(blockAt c s p i).addr + s.uadj p i, s.bsize p - s.uadj p i⟩

/-- The contract's view: allocated blocks of live pages. -/
def absL (c : Cfg) (s : State) : Heap :=
  fun x => ∃ p b, s.mode p ≠ .dead ∧ b ∈ (s.page p).allocated ∧ x = userAt c s p b

/-- What each action is in the contract. -/
def Linearizes (c : Cfg) (s : State) : Act → State → Prop
  | .alloc _ p size align _, s' =>
    ∃ b, Spec.Step (absL c s) (.malloc size align (some (userAt c s' p b))) (absL c s')
  | .freeLocal _ p b _, s' => Spec.Step (absL c s) (.free (userAt c s p b).addr) (absL c s')
  | .push _ p b, s' => Spec.Step (absL c s) (.free (userAt c s p b).addr) (absL c s')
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
  obtain ⟨-, -, fit, -⟩ := (inv.page p).geom nd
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
    obtain ⟨-, pos, -⟩ := (inv.page p).geom hp
    have := (Geometry.block_disjoint ⟨(s.area p).1 * c.sliceSize + s.boff p, s.bsize p, pos⟩
      (ne.resolve_left (· rfl)))
    simpa [Geometry.block, blockAt] using this
  · have bi := blockAt_inSlices inv hp hi
    have bj := blockAt_inSlices inv hq hj
    unfold Alloc.Disjoint
    rcases slices_disjoint inv hp hq e with h | h
    · have := Nat.mul_le_mul_right c.sliceSize h; omega
    · have := Nat.mul_le_mul_right c.sliceSize h; omega

/-- An allocated block of a live page: in range, and its pointer inside it. -/
theorem alloc_facts (inv : Inv c s) {p : PageId} {b : Nat} (nd : s.mode p ≠ .dead)
    (hb : b ∈ (s.page p).allocated) : b < c.blocks ∧ s.uadj p b < s.bsize p :=
  ⟨allocated_lt inv nd hb, ((inv.page p).adjIn b hb).1⟩

/-- What two different allocated blocks gave the program does not overlap. -/
theorem user_disjoint (inv : Inv c s) {p q : PageId} {i j : Nat} (hp : s.mode p ≠ .dead)
    (hq : s.mode q ≠ .dead) (hi : i ∈ (s.page p).allocated) (hj : j ∈ (s.page q).allocated)
    (ne : p ≠ q ∨ i ≠ j) : (userAt c s p i).Disjoint (userAt c s q j) := by
  obtain ⟨hi1, hi2⟩ := alloc_facts inv hp hi
  obtain ⟨hj1, hj2⟩ := alloc_facts inv hq hj
  have d := block_disjoint inv hp hq hi1 hj1 ne
  simp only [Alloc.Disjoint, userAt, blockAt] at d ⊢
  omega

theorem user_ne (inv : Inv c s) {p q : PageId} {i j : Nat} (hp : s.mode p ≠ .dead)
    (hq : s.mode q ≠ .dead) (hi : i ∈ (s.page p).allocated) (hj : j ∈ (s.page q).allocated)
    (ne : p ≠ q ∨ i ≠ j) : userAt c s p i ≠ userAt c s q j := by
  intro e
  have d := user_disjoint inv hp hq hi hj ne
  rw [e] at d
  have := (alloc_facts inv hq hj).2
  simp only [Alloc.Disjoint, userAt] at d
  omega

/-- Where a live page's blocks are, and where the program's pointers into
its allocated blocks are, did not change. -/
def SameGeom (s s' : State) (p : PageId) : Prop :=
  s'.area p = s.area p ∧ s'.bsize p = s.bsize p ∧ s'.boff p = s.boff p ∧ s'.uadj p = s.uadj p

theorem SameGeom.userAt {s s' : State} {p : PageId} (g : SameGeom s s' p) (i : Nat) :
    Rimalloc.Proofs.userAt c s' p i = Rimalloc.Proofs.userAt c s p i := by
  obtain ⟨g1, g2, g3, g4⟩ := g
  simp [Rimalloc.Proofs.userAt, blockAt, g1, g2, g3, g4]

/-- A step that keeps which blocks are allocated in live pages, and where
the live pages are, is invisible to the contract. -/
theorem stutter {s' : State}
    (h : ∀ p b, (s'.mode p ≠ .dead ∧ b ∈ (s'.page p).allocated) ↔
      (s.mode p ≠ .dead ∧ b ∈ (s.page p).allocated))
    (hg : ∀ p, s.mode p ≠ .dead → SameGeom s s' p) :
    ∀ x, absL c s' x ↔ absL c s x := by
  intro x
  simp only [absL]
  constructor
  · rintro ⟨p, b, h1, h2, rfl⟩
    obtain ⟨n1, n2⟩ := (h p b).1 ⟨h1, h2⟩
    exact ⟨p, b, n1, n2, (hg p n1).userAt b⟩
  · rintro ⟨p, b, h1, h2, rfl⟩
    exact ⟨p, b, ((h p b).2 ⟨h1, h2⟩).1, ((h p b).2 ⟨h1, h2⟩).2, ((hg p h1).userAt b).symm⟩

/-- Removing block `b` of live page `p` from the allocated list is `free`. -/
theorem free_step (inv : Inv c s) {s' : State} {p : PageId} {b : Nat}
    (nd : s.mode p ≠ .dead) (hb : b ∈ (s.page p).allocated)
    (h : ∀ q i, (s'.mode q ≠ .dead ∧ i ∈ (s'.page q).allocated) ↔
      (s.mode q ≠ .dead ∧ i ∈ (s.page q).allocated ∧ (q ≠ p ∨ i ≠ b)))
    (hg : ∀ q, s.mode q ≠ .dead → SameGeom s s' q) :
    Spec.Step (absL c s) (.free (userAt c s p b).addr) (absL c s') := by
  refine Spec.Step.free ⟨p, b, nd, hb, rfl⟩ fun x => ?_
  simp only [absL]
  constructor
  · rintro ⟨q, i, h1, h2, rfl⟩
    obtain ⟨n1, n2, n3⟩ := (h q i).1 ⟨h1, h2⟩
    rw [(hg q n1).userAt i]
    exact ⟨⟨q, i, n1, n2, rfl⟩, user_ne inv n1 nd n2 hb n3⟩
  · rintro ⟨⟨q, i, h1, h2, rfl⟩, ne⟩
    have : q ≠ p ∨ i ≠ b := by
      by_cases e : q = p
      · subst e; exact Or.inr fun e' => ne (e' ▸ rfl)
      · exact Or.inl e
    exact ⟨q, i, ((h q i).2 ⟨h1, h2, this⟩).1, ((h q i).2 ⟨h1, h2, this⟩).2,
      ((hg q h1).userAt i).symm⟩

/-- Only `init` places a page, and only a dead one; live pages stay put.
Only `alloc` sets where a pointer points into its block. -/
theorem step_geom (inv : Inv c s) {a : Act} (h : step c ord s a = some o)
    (hna : ∀ t p size align adj, a ≠ .alloc t p size align adj) :
    ∀ p, s.mode p ≠ .dead → SameGeom s o.s p := by
  intro p hp
  cases a with
  | init t q st n bs bo =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨-, gb, -⟩ := g; cases h
      have : p ≠ q := by intro e; subst e; exact hp ((inv.page p).unborn gb).1
      unfold SameGeom; step_simp; simp [this]
    · cases h
  | alloc t q size align adj => exact absurd rfl (hna t q size align adj)
  | _ =>
    all_goals simp only [step] at h
    all_goals (repeat' split at h)
    all_goals first | (cases h; done) |
      (cases h; exact ⟨by step_simp, by step_simp, by step_simp, by step_simp⟩)

/-- Every step from a state satisfying the invariant is one contract step
(`alloc`, `freeLocal`, `push`) or invisible to the contract. -/
theorem linearizes_of_inv (inv : Model.Inv c s) {a : Act}
    (h : step c ord s a = some o) : Linearizes c s a o.s := by
  have hg := step_geom inv h
  cases a with
  | alloc t p size align adj =>
    simp only [step] at h
    split at h
    · rename_i b pg heq
      split at h
      · rename_i g; obtain ⟨gh, gsz, gadj, gal, -⟩ := g
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_holder (inv.page p) gh
        obtain ⟨hb, rfl⟩ := Page.alloc_eq heq
        have hblt : b < c.blocks := pres ▸ pinv.free_lt hb
        have hnb : b ∉ (s.page p).allocated := fun m => pinv.free_not_allocated hb m
        refine ⟨b, Spec.Step.mallocOk ?_ ?_ ?_ ?_ ?_⟩
        · simp only [userAt, Out.map_s, Out.touchAll_bsize, Out.touchAll_uadj, upd_apply,
            ↓reduceIte]; omega
        · simp only [userAt, Out.map_s, Out.touchAll_bsize, Out.touchAll_uadj, upd_apply,
            ↓reduceIte]; omega
        · simpa [userAt, blockAt, Nat.add_assoc] using gal
        · rintro x ⟨q, i, h1, h2, rfl⟩
          obtain ⟨hi1, hi2⟩ := alloc_facts inv h1 h2
          have ne : p ≠ q ∨ b ≠ i := by
            by_cases e : p = q
            · subst e; exact Or.inr fun e' => hnb (e' ▸ h2)
            · exact Or.inl e
          have d := block_disjoint inv nd h1 hblt hi1 ne
          simp only [Alloc.Disjoint, userAt, blockAt, Out.map_s, Out.touchAll_bsize,
            Out.touchAll_uadj, Out.touchAll_area, Out.touchAll_boff, upd_apply, ↓reduceIte] at d ⊢
          omega
        · intro x
          have eqU : ∀ q i, (q ≠ p ∨ i ≠ b) → userAt c
              ((⟨s, false⟩ : Out).touchAll t [.fields p, .blk p b]).s q i = userAt c s q i ∧
              (if q = p then upd (s.uadj p) b adj else s.uadj q) i = s.uadj q i := by
            intro q i ne
            refine ⟨by simp [userAt, blockAt], ?_⟩
            by_cases e : q = p
            · subst e; simp only [↓reduceIte, upd_apply]
              rcases ne with ne | ne
              · exact absurd rfl ne
              · simp [ne]
            · simp [e]
          simp only [absL, userAt, blockAt, Out.map_s, Out.touchAll_page, Out.touchAll_mode,
            Out.touchAll_area, Out.touchAll_bsize, Out.touchAll_boff, Out.touchAll_uadj,
            upd_apply]
          constructor
          · rintro ⟨q, i, h1, h2, rfl⟩
            by_cases e : q = p
            · subst e
              simp only [↓reduceIte, List.mem_cons] at h2
              rcases h2 with rfl | h2
              · exact Or.inr (by simp)
              · have ne : i ≠ b := fun e' => hnb (e' ▸ h2)
                refine Or.inl ⟨q, i, h1, h2, ?_⟩
                simp [ne]
            · simp only [e, ↓reduceIte] at h2 h1; exact Or.inl ⟨q, i, h1, h2, by simp [e]⟩
          · rintro (⟨q, i, h1, h2, rfl⟩ | rfl)
            · refine ⟨q, i, ?_, ?_, ?_⟩
              · by_cases e : q = p
                · subst e; simpa using nd
                · simpa [e] using h1
              · by_cases e : q = p
                · subst e; simp [h2]
                · simp [e, h2]
              · by_cases e : q = p
                · subst e
                  have ne : i ≠ b := fun e' => hnb (e' ▸ h2)
                  simp [ne]
                · simp [e]
            · exact ⟨p, b, by simpa using nd, by simp, by simp⟩
      · cases h
    · cases h
  | freeLocal t p b k =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gu, -⟩ := g
      split at h
      · rename_i pg heq
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_user (inv.page p) gu
        obtain ⟨hb, rfl⟩ := Page.freeLocal_eq heq
        refine free_step inv nd hb (fun q i => ?_) (hg fun _ _ _ _ _ e => by cases e)
        simp only [Out.map_s, Out.touchAll_page, Out.touchAll_mode, Out.xread_page,
          Out.xread_mode, upd_apply]
        by_cases e : q = p
        · subst e; simp [pinv.mem_erase_allocated] <;> grind
        · simp [e]
      · cases h
    · cases h
  | push t p b =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gu, -⟩ := g
      split at h
      · rename_i pg heq
        cases h
        obtain ⟨nd, pinv, pres⟩ := live_of_user (inv.page p) gu
        obtain ⟨hb, rfl⟩ := Page.pushTF_eq heq
        refine free_step inv nd hb (fun q i => ?_) (hg fun _ _ _ _ _ e => by cases e)
        simp only [Out.map_s, Out.rmwTf_page, Out.rmwTf_mode, Out.touch_page, Out.touch_mode,
          upd_apply]
        by_cases e : q = p
        · subst e; simp [pinv.mem_erase_allocated] <;> grind
        · simp [e]
      · cases h
    · cases h
  | init t p st n bs bo =>
    replace hg := hg fun _ _ _ _ _ e => by cases e
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gt, gb, -⟩ := g; cases h
      have gm := ((inv.page p).unborn gb).1
      refine stutter (fun q i => ?_) hg
      simp only [Out.map_s, Out.touchAll_page, Out.touchAll_mode, Out.checkAll_s,
        Out.rmwSlices_page, Out.rmwSlices_mode, xsimp, upd_apply]
      by_cases e : q = p
      · subst e; simp [gm, Page.empty]
      · simp [e]
    · cases h
  | release t p =>
    replace hg := hg fun _ _ _ _ _ e => by cases e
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
    replace hg := hg fun _ _ _ _ _ e => by cases e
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
    | rearm t p | use t p _ | handoff t _ p _ | markInterior t p _ | clearInterior t p =>
    replace hg := hg fun _ _ _ _ _ e => by cases e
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
           Out.rmwTf_page, Out.rmwTf_mode, Out.check_s, xsimp, upd_apply]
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
  refine ⟨fun x ⟨p, b, nd, hb, e⟩ => ?_,
    fun x y ⟨p, i, h1, h2, ex⟩ ⟨q, j, h3, h4, ey⟩ ne => ?_⟩
  · subst e; have := (alloc_facts inv nd hb).2; simp only [userAt]; omega
  subst ex ey
  refine user_disjoint inv h1 h3 h2 h4 ?_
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

/-! ## From a pointer back to its block -/

/-- Where page `p`'s first block starts (`mi_page_start`). -/
def pageStart (c : Cfg) (s : State) (p : PageId) : Nat := (s.area p).1 * c.sliceSize + s.boff p

/-- `_mi_page_ptr_unalign` if the interior flag is set, else the pointer. -/
def unalign (c : Cfg) (s : State) (p : PageId) (a : Nat) (interior : Bool) : Nat :=
  if interior then a - (a - pageStart c s p) % s.bsize p else a

/-- **A freed pointer resolves to its block.** For a pointer the program
holds, the page map names its page, and the free path, rounding down when it
reads the interior flag, finds the start of its block. -/
theorem free_resolves_of {W : Loc → Prop} {p : PageId} {b : Nat} {u : Tid} {k : Nat} (inv : Inv c s)
    (x : XPage c s W p) (hu : s.user p b = some u) (hp : s.pending p b = false)
    (hr : XReadable s u p k) :
    s.pmap ((userAt c s p b).addr / c.sliceSize) = some p ∧
    unalign c s p (userAt c s p b).addr (xat s p k).interior = (blockAt c s p b).addr := by
  obtain ⟨hb, hd, -⟩ := (inv.page p).userAlloc b u hu
  obtain ⟨hlt, hin⟩ := (inv.page p).adjIn b hb
  refine ⟨?_, ?_⟩
  · have zpos : 0 < c.sliceSize := by
      apply Nat.pos_of_ne_zero; intro z; simp [z] at hin
    apply ((inv.slice _).reg p).2
    refine ⟨hd, ?_⟩
    simp only [sliceRange, List.mem_range', userAt, blockAt]
    refine ⟨(s.boff p + b * s.bsize p + s.uadj p b) / c.sliceSize, ?_, ?_⟩
    · exact (Nat.div_lt_iff_lt_mul zpos).2 hin
    · rw [show (s.area p).1 * c.sliceSize + s.boff p + b * s.bsize p + s.uadj p b =
          (s.boff p + b * s.bsize p + s.uadj p b) + c.sliceSize * (s.area p).1 by
          rw [Nat.mul_comm]; omega]
      rw [Nat.add_mul_div_left _ _ zpos]; omega
  · unfold unalign
    split
    · have e : (userAt c s p b).addr - pageStart c s p = s.uadj p b + s.bsize p * b := by
        simp only [userAt, blockAt, pageStart]; rw [Nat.mul_comm (s.bsize p) b]; omega
      rw [e, Nat.add_mul_mod_self_left, Nat.mod_eq_of_lt hlt]
      simp only [userAt]; omega
    · rename_i hi
      have : s.uadj p b = 0 := by
        apply Classical.byContradiction; intro hz
        exact hi (interior_seen_of x hu hp (Nat.pos_of_ne_zero hz) hr)
      simp [userAt, this]

theorem free_resolves (hs : Sufficient ord) (hr : Reachable c ord s) {p : PageId} {b : Nat}
    {u : Tid} {k : Nat} (hu : s.user p b = some u) (hp : s.pending p b = false)
    (hrd : XReadable s u p k) :
    s.pmap ((userAt c s p b).addr / c.sliceSize) = some p ∧
    unalign c s p (userAt c s p b).addr (xat s p k).interior = (blockAt c s p b).addr :=
  free_resolves_of (reachable_inv hs hr) (reachable_xpage hs hr p) hu hp hrd

end Rimalloc.Proofs
