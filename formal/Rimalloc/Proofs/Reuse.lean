import Rimalloc.Proofs.ThreadId

/-!
# Reusing slices does not race

A page's memory may be the memory of earlier pages on the same slices
(`State.prior`). The race checker works per location, and the locations of
a new page are new names. So the question here is whether whoever touches
the new page's memory has also seen every access to the old pages' memory.

`init` checks that the creating thread has. `reachable_reuse` shows it
carries on: in every reachable state, any thread view or message that has
seen the latest write of a location of page `p`'s memory has also seen the
latest write of every location of every page that lived on `p`'s slices
before (`Closed`). So no thread ever accesses reused memory without
happening after every access to it from the page before.
-/

namespace Rimalloc.Model

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-- The locations of the pages that lived on `p`'s slices before it. -/
def priorLocs (c : Cfg) (s : State) (p : PageId) : List Loc := (s.prior p).flatMap (locs c)

/-- A view that has seen a location of page `p`'s memory has seen every
location of `p`'s prior pages. -/
def Closed (c : Cfg) (s : State) (v : View) : Prop :=
  ∀ p, ∀ l ∈ pageLocs c p, v l = true → ∀ l' ∈ priorLocs c s p, v l' = true

/-- Every thread view and every message is closed. -/
structure AllClosed (c : Cfg) (s : State) : Prop where
  view : ∀ u, Closed c s (s.view u)
  msgTf : ∀ r, Closed c s (s.msgTf r)
  msgBit : ∀ r, Closed c s (s.msgBit r)
  msgSlice : ∀ j, Closed c s (s.msgSlice j)

/-- The reuse invariant. -/
structure ReuseInv (c : Cfg) (s : State) : Prop where
  priorDead : ∀ p q, q ∈ s.prior p → s.mode q = .dead ∧ s.born q = true ∧ q ≠ p
  closed : AllClosed c s

theorem Closed.join {v w : View} (hv : Closed c s v) (hw : Closed c s w) : Closed c s (v.join w) := by
  intro p l hl h l' hl'
  simp only [View.join_apply, Bool.or_eq_true] at h ⊢
  rcases h with h | h
  · exact Or.inl (hv p l hl h l' hl')
  · exact Or.inr (hw p l hl h l' hl')

theorem Closed.false : Closed c s (fun _ => false) := by
  intro p l _ h; cases h

/-- `l` is not a location of any page's prior pages. -/
def NotPrior (c : Cfg) (s : State) (l : Loc) : Prop := ∀ p, ∀ l' ∈ priorLocs c s p, l' ≠ l

theorem mem_priorLocs {p : PageId} {l : Loc} (h : l ∈ priorLocs c s p) :
    ∃ q ∈ s.prior p, l.page = q := by
  obtain ⟨q, hq, hl⟩ := List.mem_flatMap.1 h
  exact ⟨q, hq, mem_pageLocs hl⟩

/-- A location of a page that no page lists as prior is not a prior location. -/
theorem notPrior_of_page {l : Loc} (h : ∀ p, l.page ∉ s.prior p) : NotPrior c s l := by
  intro p l' hl' e
  obtain ⟨q, hq, hpq⟩ := mem_priorLocs hl'
  subst e; exact h p (hpq ▸ hq)

namespace Out

theorem closed_touch (o : Out) (t : Tid) (l : Loc) (hc : AllClosed c o.s)
    (hf : o.s.view t l = true) (hn : NotPrior c o.s l) : AllClosed c (o.touch t l).s := by
  refine ⟨fun u p l0 hl0 h l' hl' => ?_, fun r p l0 hl0 h l' hl' => ?_,
    fun r p l0 hl0 h l' hl' => ?_, fun j p l0 hl0 h l' hl' => ?_⟩ <;>
    simp only [touch_view, touch_msgTf, touch_msgBit, touch_msgSlice, touch_prior,
      priorLocs] at h hl' ⊢ <;>
    have ne : l' ≠ l := hn p l' hl' <;> simp only [ne, ↓reduceIte]
  · by_cases e : l0 = l
    · subst e; simp only [↓reduceIte, decide_eq_true_eq] at h; subst h
      exact hc.view u p l0 hl0 hf l' hl'
    · simp only [e, ↓reduceIte] at h; exact hc.view u p l0 hl0 h l' hl'
  · by_cases e : l0 = l
    · simp [e] at h
    · simp only [e, ↓reduceIte] at h; exact hc.msgTf r p l0 hl0 h l' hl'
  · by_cases e : l0 = l
    · simp [e] at h
    · simp only [e, ↓reduceIte] at h; exact hc.msgBit r p l0 hl0 h l' hl'
  · by_cases e : l0 = l
    · simp [e] at h
    · simp only [e, ↓reduceIte] at h; exact hc.msgSlice j p l0 hl0 h l' hl'

theorem closed_touchAll (o : Out) (t : Tid) (ls : List Loc) (hc : AllClosed c o.s)
    (hf : ∀ l ∈ ls, o.s.view t l = true) (hn : ∀ l ∈ ls, NotPrior c o.s l) :
    AllClosed c (o.touchAll t ls).s := by
  induction ls generalizing o with
  | nil => exact hc
  | cons l ls ih =>
    rw [touchAll_cons]
    apply ih
    · exact closed_touch o t l hc (hf l (by simp)) (hn l (by simp))
    · intro k hk
      by_cases e : k = l
      · subst e; simp
      · simp [e, hf k (List.mem_cons_of_mem _ hk)]
    · intro k hk p l' hl'
      exact hn k (List.mem_cons_of_mem _ hk) p l' (by simpa [priorLocs] using hl')

theorem closed_prior {s' : State} (h : s'.prior = s.prior) {v : View} :
    Closed c s' v ↔ Closed c s v := by
  simp only [Closed, priorLocs, h]

/-- Updates that keep views, messages and prior pages keep everything closed. -/
theorem closed_fields {s' : State} (hc : AllClosed c s) (hv : s'.view = s.view)
    (h1 : s'.msgTf = s.msgTf) (h2 : s'.msgBit = s.msgBit) (h3 : s'.msgSlice = s.msgSlice)
    (hp : s'.prior = s.prior) : AllClosed c s' := by
  refine ⟨fun u => ?_, fun r => ?_, fun r => ?_, fun j => ?_⟩ <;> rw [closed_prior hp]
  · rw [hv]; exact hc.view u
  · rw [h1]; exact hc.msgTf r
  · rw [h2]; exact hc.msgBit r
  · rw [h3]; exact hc.msgSlice j

/-- A final update that keeps views, messages and prior pages, whatever
state it is applied to. -/
theorem closed_map (o : Out) (f : State → State) (hc : AllClosed c o.s)
    (hv : ∀ s, (f s).view = s.view) (h1 : ∀ s, (f s).msgTf = s.msgTf)
    (h2 : ∀ s, (f s).msgBit = s.msgBit) (h3 : ∀ s, (f s).msgSlice = s.msgSlice)
    (hp : ∀ s, (f s).prior = s.prior) : AllClosed c (o.map f).s :=
  closed_fields hc (hv _) (h1 _) (h2 _) (h3 _) (hp _)

/-- Joining one thread's view into another's (a program hand-off). -/
theorem closed_handoff {s' : State} (hc : AllClosed c s) (u t : Tid)
    (hv : s'.view = upd s.view u ((s.view u).join (s.view t)))
    (h1 : s'.msgTf = s.msgTf) (h2 : s'.msgBit = s.msgBit) (h3 : s'.msgSlice = s.msgSlice)
    (hp : s'.prior = s.prior) : AllClosed c s' := by
  refine ⟨fun w => ?_, fun r => ?_, fun r => ?_, fun j => ?_⟩ <;> rw [closed_prior hp]
  · rw [hv]
    by_cases e : w = u
    · subst e; simp only [upd_same]; exact (hc.view w).join (hc.view t)
    · simp only [upd_ne _ _ e]; exact hc.view w
  · rw [h1]; exact hc.msgTf r
  · rw [h2]; exact hc.msgBit r
  · rw [h3]; exact hc.msgSlice j

theorem closed_check (o : Out) (t : Tid) (l : Loc) (hc : AllClosed c o.s) :
    AllClosed c (o.check t l).s := hc

/-- The thread-id word's locations are not page memory. -/
theorem locs_not_xw {p q : PageId} {k : Nat} : Loc.xw q k ∉ locs c p := by
  simp [locs, pageLocs, accLocs]

theorem priorLocs_not_xw {s : State} {p q : PageId} {k : Nat} : Loc.xw q k ∉ priorLocs c s p := by
  simp only [priorLocs, List.mem_flatMap, not_exists, not_and]
  intro r _ h; exact locs_not_xw h

/-- A view that changed only at locations of thread-id words stays closed. -/
theorem Closed.congr {s s' : State} {v v' : View} (hp : s'.prior = s.prior)
    (hv : ∀ l, (∀ q k, l ≠ .xw q k) → v' l = v l) (h : Closed c s v) : Closed c s' v' := by
  intro p l hl hv' l' hl'
  have nx : ∀ {l}, l ∈ locs c p ∨ l ∈ priorLocs c s p → ∀ q k, l ≠ .xw q k := by
    rintro l (m | m) q k rfl
    · exact locs_not_xw m
    · exact priorLocs_not_xw m
  have e : priorLocs c s' p = priorLocs c s p := by simp only [priorLocs, hp]
  rw [e] at hl'
  rw [hv _ (nx (Or.inr hl'))]
  exact h p l hl (by rwa [← hv _ (nx (Or.inl (List.mem_append_left _ hl)))]) l' hl'

theorem closed_xappend (o : Out) (t : Tid) (p : PageId) (f : XWord → XWord)
    (hc : AllClosed c o.s) : AllClosed c (o.xappend t p f).s := by
  refine ⟨fun u => Closed.congr (v := o.s.view u) rfl (fun l hl => ?_) (hc.view u),
    fun r => Closed.congr (v := o.s.msgTf r) rfl (fun l hl => ?_) (hc.msgTf r),
    fun r => Closed.congr (v := o.s.msgBit r) rfl (fun l hl => ?_) (hc.msgBit r),
    fun j => Closed.congr (v := o.s.msgSlice j) rfl (fun l hl => ?_) (hc.msgSlice j)⟩ <;>
  simp [hl]

theorem closed_xwrite (o : Out) (t : Tid) (p : PageId) (f : XWord → XWord)
    (hc : AllClosed c o.s) : AllClosed c (o.xwrite t p f).s := by
  have h := closed_xappend (c := c) o t p f hc
  exact ⟨fun u => Closed.congr rfl (fun _ _ => rfl) (h.view u),
    fun r => Closed.congr rfl (fun _ _ => rfl) (h.msgTf r),
    fun r => Closed.congr rfl (fun _ _ => rfl) (h.msgBit r),
    fun j => Closed.congr rfl (fun _ _ => rfl) (h.msgSlice j)⟩

theorem closed_xread (o : Out) (t : Tid) (p : PageId) (k : Nat)
    (hc : AllClosed c o.s) : AllClosed c (o.xread t p k).s := by
  refine ⟨fun u => ?_, hc.msgTf, hc.msgBit, hc.msgSlice⟩
  refine Closed.congr rfl (fun l hl => ?_) (hc.view u)
  simp only [Out.xread_view]
  split
  · rename_i h; exact absurd h.2 (hl p k)
  · rfl

theorem closed_checkAll (o : Out) (t : Tid) (ls : List Loc) (hc : AllClosed c o.s) :
    AllClosed c (o.checkAll t ls).s := by rw [checkAll_s]; exact hc

/-- An acquire joins a closed message into a closed view. -/
theorem closed_acq (o : Out) (t : Tid) (m : View) (hc : AllClosed c o.s) (hm : Closed c o.s m) :
    AllClosed c { o.s with view := upd o.s.view t ((o.s.view t).join m) } := by
  refine ⟨fun u => ?_, hc.msgTf, hc.msgBit, hc.msgSlice⟩
  show Closed c o.s (upd o.s.view t ((o.s.view t).join m) u)
  by_cases e : u = t
  · subst e; simp only [upd_same]; exact (hc.view u).join hm
  · simp only [upd_ne _ _ e]; exact hc.view u

theorem closed_relTf (o : Out) (t : Tid) (p : PageId) (hc : AllClosed c o.s) :
    AllClosed c { o.s with msgTf := upd o.s.msgTf p ((o.s.msgTf p).join (o.s.view t)) } := by
  refine ⟨hc.view, fun r => ?_, hc.msgBit, hc.msgSlice⟩
  show Closed c o.s (upd o.s.msgTf p ((o.s.msgTf p).join (o.s.view t)) r)
  by_cases e : r = p
  · subst e; simp only [upd_same]; exact (hc.msgTf r).join (hc.view t)
  · simp only [upd_ne _ _ e]; exact hc.msgTf r

theorem closed_relBit (o : Out) (t : Tid) (p : PageId) (hc : AllClosed c o.s) :
    AllClosed c { o.s with msgBit := upd o.s.msgBit p ((o.s.msgBit p).join (o.s.view t)) } := by
  refine ⟨hc.view, hc.msgTf, fun r => ?_, hc.msgSlice⟩
  show Closed c o.s (upd o.s.msgBit p ((o.s.msgBit p).join (o.s.view t)) r)
  by_cases e : r = p
  · subst e; simp only [upd_same]; exact (hc.msgBit r).join (hc.view t)
  · simp only [upd_ne _ _ e]; exact hc.msgBit r

theorem closed_relSlices (o : Out) (t : Tid) (js : List Nat) (hc : AllClosed c o.s) :
    AllClosed c
      { o.s with msgSlice := fun j => if j ∈ js then (o.s.msgSlice j).join (o.s.view t) else o.s.msgSlice j } := by
  refine ⟨hc.view, hc.msgTf, hc.msgBit, fun j => ?_⟩
  show Closed c o.s (if j ∈ js then (o.s.msgSlice j).join (o.s.view t) else o.s.msgSlice j)
  split
  · exact (hc.msgSlice j).join (hc.view t)
  · exact hc.msgSlice j

theorem closed_anySlices (hc : AllClosed c s) (js : List Nat) :
    Closed c s (fun l => js.any fun j => s.msgSlice j l) := by
  intro p l hl h l' hl'
  simp only [List.any_eq_true] at h ⊢
  obtain ⟨j, hj, hm⟩ := h
  exact ⟨j, hj, hc.msgSlice j p l hl hm l' hl'⟩

theorem closed_rmwTf (o : Out) (ord : Ord) (t : Tid) (p : PageId) (hc : AllClosed c o.s)
    (hf : o.s.view t (.acc t p) = true) (hn : NotPrior c o.s (.acc t p)) :
    AllClosed c (o.rmwTf ord t p).s := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;> simp only [rmwTf, ↓reduceIte, Bool.false_eq_true]
  · exact closed_touch _ t _ (closed_check _ t _ hc) hf hn
  · apply closed_relTf
    exact closed_touch _ t _ (closed_check _ t _ hc) hf hn
  · apply closed_touch _ t _ (closed_acq (o.check t (.hdr p)) t _ (closed_check o t _ hc) (hc.msgTf p))
    · simp [hf]
    · exact hn
  · apply closed_relTf
    apply closed_touch _ t _ (closed_acq (o.check t (.hdr p)) t _ (closed_check o t _ hc) (hc.msgTf p))
    · simp [hf]
    · exact hn

theorem closed_rmwBit (o : Out) (ord : Ord) (t : Tid) (p : PageId) (hc : AllClosed c o.s) :
    AllClosed c (o.rmwBit ord t p).s := by
  obtain ⟨a, r⟩ := ord
  have hacq : AllClosed c (if a = true then
      { o with s := { o.s with view := upd o.s.view t ((o.s.view t).join (o.s.msgBit p)) } } else o).s := by
    split
    · exact closed_acq o t _ hc (hc.msgBit p)
    · exact hc
  simp only [rmwBit]
  split
  · exact closed_relBit _ t p hacq
  · exact hacq

theorem closed_rmwSlices (o : Out) (ord : Ord) (t : Tid) (js : List Nat) (hc : AllClosed c o.s) :
    AllClosed c (o.rmwSlices ord t js).s := by
  obtain ⟨a, r⟩ := ord
  have hacq : AllClosed c (if a = true then
      { o with s := { o.s with view := upd o.s.view t (fun l => o.s.view t l || js.any fun j => o.s.msgSlice j l) } }
      else o).s := by
    split
    · exact closed_acq o t _ hc (closed_anySlices hc js)
    · exact hc
  simp only [rmwSlices]
  split
  · exact closed_relSlices _ t js hacq
  · exact hacq

end Out

end Rimalloc.Model

namespace Rimalloc.Model

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-- Locations of a live page are not prior locations of any page. -/
theorem notPrior_live (ri : ReuseInv c s) {l : Loc} (hl : s.mode l.page ≠ .dead) {s' : State}
    (hp : s'.prior = s.prior) : NotPrior c s' l := by
  apply notPrior_of_page
  intro p hm
  rw [hp] at hm
  exact hl (ri.priorDead p _ hm).1

macro "race_simp" : tactic => `(tactic| simp only [Out.map_s, Out.map_race,
  Out.touch_race, Out.touch_view, Out.touchAll_race, Out.touchAll_view,
  Out.checkAll_s, Out.checkAll_race, Out.check_s, Out.check_race,
  Out.rmwTf_race, Out.rmwTf_view, Out.rmwBit_race, Out.rmwBit_view, Out.rmwSlices_race,
  Out.rmwSlices_view, xsimp, Out.acqView_apply, upd_apply, ite_app, View.join_apply,
  List.any_cons, List.any_nil, List.any_map, List.any_eq_false, Bool.or_false,
  Bool.false_or, Bool.not_eq_true', Bool.not_eq_false', Bool.or_eq_false_iff,
  Bool.or_eq_true, ne_eq, List.mem_cons, List.mem_map, blkLocs, pageLocs] at *)

set_option hygiene false in
/-- Closedness after a step that keeps the prior pages: apply the operation
lemmas from the outside in, then discharge freshness from race freedom and
"not prior" from the page being live. -/
macro "closed_tac" : tactic => `(tactic| (
  first
    | ((apply Out.closed_map) <;> (try (intro _; rfl)))
    | ((apply Out.closed_handoff (hc := ri.closed)) <;> rfl)
    | skip
  repeat first
    | exact ri.closed
    | apply Out.closed_xwrite
    | apply Out.closed_xappend
    | apply Out.closed_xread
    | ((apply Out.closed_map) <;> (try (intro _; rfl)))
    | apply Out.closed_rmwBit
    | apply Out.closed_rmwSlices
    | apply Out.closed_rmwTf
    | apply Out.closed_touchAll
    | apply Out.closed_touch
  all_goals first
    | (intro l hl; apply notPrior_live ri _ (by step_simp); race_simp; grind [Loc.page])
    | (apply notPrior_live ri _ (by step_simp); simp only [Loc.page]; exact hl)
    | (race_simp; grind)
    | (intro l hl; race_simp; grind)))

set_option maxHeartbeats 4000000 in
/-- Every step but `init` keeps the reuse invariant. -/
theorem reuse_step_noninit (hs : Sufficient ord) (inv : Inv c s)
    (xi : ∀ p, XPage c s (fun _ => False) p) (ri : ReuseInv c s) {a : Act}
    (h : step c ord s a = some o) (hi : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) : ReuseInv c o.s := by
  have hl := step_live inv h hi
  have hr := (step_preserves hs inv (Rimalloc.Proofs.freeLocal_holder_of inv xi h fun _ _ _ _ _ _ e => e) h).1
  have ha := inv.ownAcc
  have hpr : o.s.prior = s.prior := by
    cases a with
    | init t p st n bs bo => exact absurd rfl (hi t p st n bs bo)
    | _ =>
      all_goals simp only [step] at h
      all_goals (repeat' split at h)
      all_goals first | (cases h; done) | (cases h; step_simp)
  refine ⟨fun p q hq => ?_, ?_⟩
  · rw [hpr] at hq
    obtain ⟨h1, h2, h3⟩ := ri.priorDead p q hq
    have bo : o.s.born = s.born := by
      by_cases hr' : ∃ t p, a = .release t p
      · obtain ⟨t, p, rfl⟩ := hr'
        simp only [step] at h; split at h
        · cases h; step_simp
        · cases h
      · exact (step_slice_fields inv h hi (fun t p e => hr' ⟨t, p, e⟩)).2.2.2.1
    exact ⟨step_dead inv h hi h1, bo ▸ h2, h3⟩
  · cases a with
    | init t p st n bs bo => exact absurd rfl (hi t p st n bs bo)
    | _ =>
      all_goals simp only [Act.page] at hl
      all_goals simp only [step] at h
      all_goals (repeat' split at h)
      all_goals first
        | (cases h; done)
        | (cases h; closed_tac)

end Rimalloc.Model

namespace Rimalloc.Model

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-- Giving page `p` its prior pages `qs` keeps everything closed when only
thread `t` has seen `p`'s memory, no message has, and `t` has seen every
location of `qs`. -/
theorem closed_newPrior {Y F : State} (p : PageId) (qs : List PageId) (t : Tid)
    (hY : AllClosed c Y) (hv : F.view = Y.view) (hb : F.msgBit = Y.msgBit)
    (hsl : F.msgSlice = Y.msgSlice) (htf : F.msgTf = upd Y.msgTf p (fun _ => false))
    (hp : F.prior = upd Y.prior p qs)
    (only : ∀ u, ∀ l ∈ pageLocs c p, Y.view u l = true → u = t)
    (mt : ∀ r, ∀ l ∈ pageLocs c p, Y.msgTf r l = false)
    (mb : ∀ r, ∀ l ∈ pageLocs c p, Y.msgBit r l = false)
    (ms : ∀ j, ∀ l ∈ pageLocs c p, Y.msgSlice j l = false)
    (seen : ∀ l' ∈ qs.flatMap (locs c), Y.view t l' = true) : AllClosed c F := by
  have gen : ∀ v : View, Closed c Y v → (∀ l ∈ pageLocs c p, v l = true → v = Y.view t ∨ False) →
      Closed c F v := by
    intro v hv' hpv p'' l hl hvl l' hl'
    by_cases e : p'' = p
    · subst e
      simp only [priorLocs, hp, upd_same] at hl'
      rcases hpv l hl hvl with rfl | h
      · exact seen l' hl'
      · exact h.elim
    · simp only [priorLocs, hp, upd_ne _ _ e] at hl'
      exact hv' p'' l hl hvl l' (by simpa [priorLocs] using hl')
  refine ⟨fun u => ?_, fun r => ?_, fun r => ?_, fun j => ?_⟩
  · rw [hv]
    apply gen _ (hY.view u)
    intro l hl hvl
    exact Or.inl (only u l hl hvl ▸ rfl)
  · rw [htf]
    by_cases e : r = p
    · subst e; simp only [upd_same]; exact gen _ Closed.false (fun l _ h => by cases h)
    · simp only [upd_ne _ _ e]
      exact gen _ (hY.msgTf r) (fun l hl h => by rw [mt r l hl] at h; cases h)
  · rw [hb]; exact gen _ (hY.msgBit r) (fun l hl h => by rw [mb r l hl] at h; cases h)
  · rw [hsl]; exact gen _ (hY.msgSlice j) (fun l hl h => by rw [ms j l hl] at h; cases h)

/-- `init` keeps the reuse invariant: only the creating thread has seen the
new page's memory, and it has seen every location of the pages before. -/
theorem reuse_step_init (hs : Sufficient ord) (inv : Inv c s) (ri : ReuseInv c s)
    {t : Tid} {p : PageId} {st n bs bo : Nat}
    (h : step c ord s (.init t p st n bs bo) = some o) : ReuseInv c o.s := by
  have hA : (ord .pageAlloc).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gt, gb, gn, gs, gbs, gfit, gfree⟩ := g; cases h
    obtain ⟨gm, gpr, gfresh⟩ := (inv.page p).unborn gb
    simp only [List.all_eq_true, beq_iff_eq] at gfree
    have qs_ok : ∀ q ∈ (sliceRange st n).filterMap s.lastOcc,
        s.mode q = .dead ∧ s.born q = true ∧ ∀ l ∈ locs c q, ∃ j ∈ sliceRange st n, s.msgSlice j l = true := by
      intro q hq
      obtain ⟨j, hj, hlo⟩ := List.mem_filterMap.1 hq
      obtain ⟨h1, h2⟩ := (inv.slice j).free (gfree j hj) q hlo
      exact ⟨h1, (inv.slice j).last q hlo, fun l hl => ⟨j, hj, h2 l hl⟩⟩
    refine ⟨fun p' q hq => ?_, ?_⟩
    · simp only [xsimp, Out.map_s, Out.touchAll_prior, Out.checkAll_s, Out.rmwSlices_prior] at hq
      step_simp
      by_cases e : p' = p
      · subst e
        simp only [upd_same] at hq
        obtain ⟨h1, h2, -⟩ := qs_ok q hq
        have qp : q ≠ p' := by intro e; subst e; rw [gb] at h2; cases h2
        simp [qp, h1, h2]
      · simp only [upd_ne _ _ e] at hq
        obtain ⟨h1, h2, h3⟩ := ri.priorDead p' q hq
        have qp : q ≠ p := by intro e; subst e; rw [gb] at h2; cases h2
        simp [qp, h1, h2, h3]
    · generalize hXdef : ((((⟨s, false⟩ : Out).rmwSlices (ord .pageAlloc) t (sliceRange st n)).checkAll t
          (((sliceRange st n).filterMap s.lastOcc).flatMap (locs c))).touchAll t (pageLocs c p)) = X
      have hXs : AllClosed c X.s := by
        subst hXdef
        apply Out.closed_touchAll
        · rw [Out.checkAll_s]; exact Out.closed_rmwSlices _ _ _ _ ri.closed
        · intro l hl
          rw [Out.checkAll_s, Out.rmwSlices_view]
          have := gfresh t l (List.mem_append_left _ hl)
          simp [this]
        · intro l hl
          apply notPrior_of_page
          intro p' hm
          rw [Out.checkAll_s, Out.rmwSlices_prior] at hm
          have := (ri.priorDead p' _ hm).2.1
          rw [mem_pageLocs (List.mem_append_left _ hl), gb] at this; cases this
      subst hXdef
      apply Out.closed_xwrite
      refine closed_newPrior p ((sliceRange st n).filterMap s.lastOcc) t hXs ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_
      · rfl
      · rfl
      · rfl
      · rfl
      · simp
      · intro u l hl hu; simp only [Out.touchAll_view, hl, ↓reduceIte, decide_eq_true_eq] at hu; exact hu
      · intro r l hl; simp [hl]
      · intro r l hl; simp [hl]
      · intro j l hl; simp [hl]
      · intro l' hl'
        obtain ⟨q, hq, hl'⟩ := List.mem_flatMap.1 hl'
        obtain ⟨-, hbq, hm⟩ := qs_ok q hq
        have qp : q ≠ p := by intro e; subst e; rw [gb] at hbq; cases hbq
        have lnp : l' ∉ pageLocs c p := by
          intro m
          exact qp ((mem_pageLocs hl').symm.trans (mem_pageLocs (List.mem_append_left _ m)))
        obtain ⟨j, hj, hmj⟩ := hm l' hl'
        simp only [Out.touchAll_view, lnp, ↓reduceIte, Out.checkAll_s, Out.rmwSlices_view, hA,
          true_and, Bool.or_eq_true, List.any_eq_true]
        exact Or.inr ⟨j, hj, hmj⟩
  · cases h

theorem reuse_init (c : Cfg) : ReuseInv c State.init :=
  ⟨fun _ _ h => by simp [State.init] at h,
   ⟨fun _ _ _ _ _ _ h => by simp [State.init, priorLocs] at h,
    fun _ _ _ _ _ _ h => by simp [State.init, priorLocs] at h,
    fun _ _ _ _ _ _ h => by simp [State.init, priorLocs] at h,
    fun _ _ _ _ _ _ h => by simp [State.init, priorLocs] at h⟩⟩

/-- **Reusing slices does not race.** In every reachable state, a thread
(or message) that has seen a location of a page's memory has seen every
location of every page that lived on its slices before. -/
theorem reachable_reuse (hs : Sufficient ord) (h : Reachable c ord s) : ReuseInv c s := by
  induction h with
  | init => exact reuse_init c
  | step hr hst ih =>
    rename_i a
    by_cases hi : ∃ t p st n bs bo, a = .init t p st n bs bo
    · obtain ⟨t, p, st, n, bs, bo, rfl⟩ := hi
      exact reuse_step_init hs (reachable_inv hs hr) ih hst
    · exact reuse_step_noninit hs (reachable_inv hs hr) (Rimalloc.Proofs.reachable_xpage hs hr) ih hst
        (fun t p st n bs bo e => hi ⟨t, p, st, n, bs, bo, e⟩)

end Rimalloc.Model
