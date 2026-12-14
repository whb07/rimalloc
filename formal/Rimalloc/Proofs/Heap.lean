import Rimalloc.Model.Heap
import Rimalloc.Proofs.Linearize

/-!
# Heap destroy (`rimalloc` v2) is safe under its precondition

`hreachable_inv`, `hreachable_raceFree`: in the model with heaps
(`Rimalloc.Model.Heap`), every reachable step keeps the page-protocol
invariant and the heap invariant `HInv`, and none races — for both arena and
OS-backed pages, for any number of threads, blocks and pages, and for any
orderings at least as strong as `requiredOrders`.
-/

namespace Rimalloc.Model

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-! ## The heap invariant -/

/-- What holds of page `p` in every reachable state with heaps. While its
heap is being destroyed: nobody claims it, it is held only by the destroying
thread or by the theap it was in, and the destroying thread has seen the
latest write of every location of the page (including all of its blocks). -/
structure HPageInv (c : Cfg) (s : HState) (p : PageId) : Prop where
  bound : c.pages ≤ p → s.mode p = .dead
  deletedDead : s.heap (s.heapOf p) = .deleted → s.mode p = .dead
  noClaimer : ∀ d t, s.heap (s.heapOf p) = .destroying d → s.mode p ≠ .dead →
    ¬Claiming s.toState t p
  holderDel : ∀ d t, s.heap (s.heapOf p) = .destroying d → s.mode p ≠ .dead →
    s.holder p = some t → t = d ∨ s.mode p = .theap t
  freshFields : ∀ d, s.heap (s.heapOf p) = .destroying d → s.mode p ≠ .dead →
    s.view d (.fields p) = true ∧ s.view d (.hdr p) = true
  freshAcc : ∀ d, s.heap (s.heapOf p) = .destroying d → s.mode p ≠ .dead →
    ∀ u < c.threads, s.view d (.acc u p) = true
  freshBlk : ∀ d, s.heap (s.heapOf p) = .destroying d → s.mode p ≠ .dead →
    ∀ b < c.blocks, s.view d (.blk p b) = true
  /-- Nobody claims a page of a heap being destroyed. -/
  notClaimed : ∀ d, s.heap (s.heapOf p) = .destroying d → s.mode p ≠ .claimed

structure HInv (c : Cfg) (s : HState) : Prop where
  core : Inv c s.toState
  page : ∀ p, HPageInv c s p
  destroying : ∀ h d, s.heap h = .destroying d → h ≠ 0 ∧ d < c.threads
  main : s.heap 0 = .live

@[simp] theorem HState.withCore_toState (s : HState) (x : State) : (s.withCore x).toState = x := rfl
@[simp] theorem HState.withCore_heapOf (s : HState) (x : State) : (s.withCore x).heapOf = s.heapOf := rfl
@[simp] theorem HState.withCore_heap (s : HState) (x : State) : (s.withCore x).heap = s.heap := rfl
@[simp] theorem HState.withCore_os (s : HState) (x : State) : (s.withCore x).os = s.os := rfl

/-- A step that leaves page `q` and its heap alone keeps `q`'s heap invariant. -/
theorem HPageInv.frame {s s' : HState} {q : PageId} (f : Frame s.toState s'.toState q)
    (ho : s'.heapOf q = s.heapOf q) (hh : s'.heap (s.heapOf q) = s.heap (s.heapOf q))
    (h : HPageInv c s q) : HPageInv c s' q := by
  have cl := f.claimingP
  refine ⟨fun hb => ?_, fun hd => ?_, fun d t hd hm hc => ?_, fun d t hd hm hh' => ?_,
    fun d hd hm => ?_, fun d hd hm u hu => ?_, fun d hd hm b hb => ?_, fun d hd => ?_⟩
  all_goals simp only [ho, hh, f.mode, f.holder] at *
  · exact h.bound hb
  · exact h.deletedDead hd
  · exact h.noClaimer d t hd hm ((cl t).1 hc)
  · exact h.holderDel d t hd hm hh'
  · exact ⟨f.view _ _ rfl (h.freshFields d hd hm).1, f.view _ _ rfl (h.freshFields d hd hm).2⟩
  · exact f.view _ _ rfl (h.freshAcc d hd hm u hu)
  · exact f.view _ _ rfl (h.freshBlk d hd hm b hb)
  · exact h.notClaimed d hd

/-- A dead page satisfies `HPageInv` vacuously. -/
theorem HPageInv.of_dead {s : HState} {q : PageId} (hd : s.mode q = .dead) :
    HPageInv c s q :=
  ⟨fun _ => hd, fun _ => hd, fun _ _ _ hm => absurd hd hm, fun _ _ _ hm => absurd hd hm,
    fun _ _ hm => absurd hd hm, fun _ _ hm => absurd hd hm, fun _ _ hm => absurd hd hm,
    fun _ _ => by rw [hd]; simp⟩

/-- A page in a live heap satisfies `HPageInv` from `bound` alone. -/
theorem HPageInv.of_live {s : HState} {q : PageId} (hl : s.heap (s.heapOf q) = .live)
    (hb : c.pages ≤ q → s.mode q = .dead) : HPageInv c s q :=
  ⟨hb, fun h => by simp [hl] at h, fun _ _ h => by simp [hl] at h,
    fun _ _ h => by simp [hl] at h, fun _ h => by simp [hl] at h,
    fun _ h => by simp [hl] at h, fun _ h => by simp [hl] at h,
    fun _ h => by simp [hl] at h⟩

set_option hygiene false in
macro "unpackH" h:ident : tactic => `(tactic| (
  obtain ⟨hbound, hdeletedDead, hnoClaimer, hholderDel, hfreshFields, hfreshAcc, hfreshBlk,
    hnotClaimed⟩ := $h
  simp only [Claiming] at hnoClaimer))

macro "hpage_tac" : tactic => `(tactic| (
  constructor <;> (try simp only [HState.withCore_toState, HState.withCore_heapOf,
    HState.withCore_heap, HState.withCore_os, Claiming]) <;>
    (try step_simp) <;> grind))

/-- The target page of a heap action, if any (`delStart`/`delFinish` touch only
views/heaps). -/
def HAct.page? : HAct → Option PageId
  | .core a => some a.page
  | .init _ p _ _ _ _ _ _ => some p
  | .delClaim _ p | .delDestroy _ p => some p
  | .delStart _ _ | .delFinish _ _ => none

/-- Every heap step leaves every page other than its target page alone. -/
theorem hstep_frame {s : HState} {o : HOut} {a : HAct} (h : hstep c ord s a = some o)
    {q : PageId} (hq : a.page? ≠ some q) : Frame s.toState o.s.toState q := by
  cases a with
  | core ca =>
    simp only [hstep] at h; split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      exact step_frame ho' (fun e => hq (by simp [HAct.page?, e]))
    · cases h
  | init t p hh os st n bs bo =>
    simp only [hstep] at h; split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      exact step_frame ho' (fun e => hq (by simp [HAct.page?, Act.page] at *; exact e.symm))
    · cases h
  | delStart d hh =>
    simp only [hstep] at h; split at h
    · cases h
      exact Frame.of_views q (fun t l hv => by simp only [upd_apply]; split <;> simp_all)
    · cases h
  | delFinish d hh =>
    simp only [hstep] at h; split at h
    · split at h
      · cases h
        exact Frame.of_views q (fun _ _ hv => hv)
      · cases h
    all_goals cases h
  | delClaim d p | delDestroy d p =>
    have hqp : q ≠ p := fun e => hq (by simp [HAct.page?, e])
    simp only [hstep] at h
    repeat' split at h
    all_goals first
      | (cases h; done)
      | (cases h
         constructor <;> intros <;> (try simp only [HState.withCore_toState]) <;> step_simp <;>
           first | rfl | assumption | (simp only [hqp, ↓reduceIte]; rfl) | grind [Loc.page])

theorem allowed_not_init {s : HState} {a : Act} (h : allowed s a = true) :
    ∀ t p st n bs bo, a ≠ .init t p st n bs bo := by
  rintro t p st n bs bo rfl; simp [allowed] at h

/-- What a heap being destroyed allows: the destroying thread takes mapped
arena pages out of the abandoned bitmap and frees empty pages. -/
theorem allowed_destroying {s : HState} {a : Act} {d : Tid}
    (hst : s.heap (s.heapOf a.page) = .destroying d) (hal : allowed s a = true) :
    (∃ p, a = .unmap d p) ∨ (∃ p, a = .release d p) := by
  cases a <;> simp only [allowed, allowed.allowedHeap, Act.page] at hal hst <;>
    (try simp only [hst] at hal) <;> simp_all

/-- A step of the page protocol, where the heap allows it. -/
theorem hstep_core (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s) {a : Act}
    (hfl : ∀ t p b k, a = .freeLocal t p b k → s.holder p = some t)
    (h : hstep c ord s (.core a) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i hal
    obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨race, cinv⟩ := step_preserves hs inv.core hfl ho'
    refine ⟨race, ⟨cinv, fun q => ?_, inv.destroying, inv.main⟩⟩
    have hq := inv.page q
    by_cases e : q = a.page
    · subst e
      have dead := step_dead inv.core ho' (allowed_not_init hal) (p := a.page)
      cases hst : s.heap (s.heapOf a.page) with
      | live =>
        exact HPageInv.of_live hst
          (fun hb => by simp only [HState.withCore_toState]; exact dead (hq.bound hb))
      | deleted =>
        exact HPageInv.of_dead (dead (hq.deletedDead hst))
      | destroying d =>
        unpackH hq
        rcases allowed_destroying hst hal with ⟨p, rfl⟩ | ⟨p, rfl⟩
        all_goals simp only [Act.page] at *
        all_goals simp only [step] at ho'
        all_goals (repeat' split at ho')
        all_goals first
          | (cases ho'; done)
          | (cases ho'; hpage_tac)
    · exact HPageInv.frame (step_frame ho' e) rfl rfl hq
  · cases h

theorem quiescent_spec {s : HState} {h : HeapId} (hq : quiescent c s h = true) {p : PageId}
    (hp : p < c.pages) (hh : s.heapOf p = h) (hm : s.mode p ≠ .dead) :
    (s.holder p = none ∨ ∃ t, s.mode p = .theap t) ∧
    ∀ t < c.threads, ¬(s.pc t = .claiming p ∨ s.pc t = .rearm p) := by
  simp only [quiescent, List.all_eq_true, List.mem_range] at hq
  have := hq p hp
  have ht : (s.mode p).isTheap = true ↔ ∃ t, s.mode p = .theap t := by
    cases s.mode p <;> simp [Mode.isTheap]
  have hm' : (s.mode p != Mode.dead) = true := by simp [hm]
  simp only [hh, hm', beq_self_eq_true, Bool.true_and, Bool.not_true, Bool.false_or,
    Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq, ht, List.all_eq_true, List.mem_range,
    Bool.not_eq_true', Bool.or_eq_false_iff] at this
  refine ⟨this.1.1, fun t hlt hc => ?_⟩
  have := this.2 t hlt
  rcases hc with hc | hc <;> simp_all

theorem hstep_init (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s)
    {t : Tid} {p : PageId} {hh : HeapId} {os : Bool} {st n bs bo : Nat}
    (h : hstep c ord s (.init t p hh os st n bs bo) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i g; obtain ⟨g1, g2⟩ := g
    obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨race, cinv⟩ := step_preserves hs inv.core (fun _ _ _ _ e => by cases e) ho'
    refine ⟨race, ⟨cinv, fun q => ?_, inv.destroying, inv.main⟩⟩
    by_cases e : q = p
    · subst e
      exact HPageInv.of_live (by simp [g1]) (fun hb => absurd g2 (Nat.not_lt.2 hb))
    · exact HPageInv.frame
        (s' := { s.withCore o'.s with heapOf := upd s.heapOf p hh, os := upd s.os p os })
        (step_frame ho' e) (by simp [e]) rfl (inv.page q)
  · cases h

theorem hstep_delStart {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {h : HeapId}
    (hst : hstep c ord s (.delStart d h) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at hst
  split at hst
  · rename_i g; obtain ⟨g0, g1, g2, g3⟩ := g
    cases hst
    have fr : ∀ q, Frame s.toState { s with
        heap := upd s.heap h (.destroying d)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }.toState q :=
      fun q => Frame.of_views q (fun t l hv => by simp only [upd_apply]; split <;> simp_all)
    refine ⟨rfl, ⟨⟨fun q => (fr q).pageInv (inv.core.page q),
      fun j => ⟨(inv.core.slice j).owner, (inv.core.slice j).cover, (inv.core.slice j).last,
        (inv.core.slice j).free, (inv.core.slice j).reg⟩, fun t p => ?_⟩,
      fun q => ?_, fun h' d' hd => ?_, ?_⟩⟩
    · simp only [upd_apply]; split <;> simp_all [inv.core.ownAcc]
    · by_cases e : s.heapOf q = h
      · have hq := inv.page q; unpackH hq
        have pi := inv.core.page q
        have live : s.mode q ≠ .dead →
            q < c.pages ∧ (s.holder q = none ∨ ∃ t, s.mode q = .theap t) ∧
            ∀ t < c.threads, ¬(s.pc t = .claiming q ∨ s.pc t = .rearm q) := by
          intro hm
          have qlt : q < c.pages := Nat.lt_of_not_le fun h => hm (hbound h)
          exact ⟨qlt, quiescent_spec g3 qlt e hm⟩
        have notCl : s.mode q ≠ .claimed := by
          intro hc
          have hm : s.mode q ≠ .dead := by rw [hc]; simp
          obtain ⟨_, hh0, _⟩ := live hm
          have := pi.claimedHolder hc
          rcases hh0 with h0 | ⟨t', ht'⟩
          · exact this h0
          · rw [hc] at ht'; cases ht'
        refine ⟨fun hb => hbound hb, fun hd => by simp [e] at hd, ?_, ?_, ?_, ?_, ?_, ?_⟩
        · intro d' t hd hm hc
          simp only [e, upd_same, HeapState.destroying.injEq] at hd; subst hd
          obtain ⟨_, _, hnc⟩ := live hm
          have hlt := (pi.claimer t hc).1
          exact hnc t hlt hc
        · intro d' t hd hm hh
          simp only [e, upd_same, HeapState.destroying.injEq] at hd; subst hd
          obtain ⟨_, hh0, _⟩ := live hm
          rcases hh0 with h0 | ⟨t', ht'⟩
          · rw [h0] at hh; cases hh
          · have := pi.theapHolder t' ht'; rw [hh] at this; cases this; exact Or.inr ht'
        · intro d' hd hm
          simp only [e, upd_same, HeapState.destroying.injEq] at hd; subst hd
          obtain ⟨qlt, _, _⟩ := live hm
          simp [inHeap, qlt, e, hm]
        · intro d' hd hm u hu
          simp only [e, upd_same, HeapState.destroying.injEq] at hd; subst hd
          obtain ⟨qlt, _, _⟩ := live hm
          simp [inHeap, qlt, e, hm]
        · intro d' hd hm b hb
          simp only [e, upd_same, HeapState.destroying.injEq] at hd; subst hd
          obtain ⟨qlt, _, _⟩ := live hm
          simp [inHeap, qlt, e, hm]
        · intro d' hd
          exact notCl
      · exact HPageInv.frame (fr q) rfl (by simp [e]) (inv.page q)
    · simp only [upd_apply] at hd
      split at hd
      · rename_i e; subst e; cases hd; exact ⟨g0, g2⟩
      · exact inv.destroying h' d' hd
    · simp only [upd_apply]; split
      · rename_i e; exact absurd e.symm g0
      · exact inv.main
  · cases hst

/-- A step that acts only on page `p` (and keeps the heap states and `p`'s
slices invariant) keeps `HInv`. -/
theorem HInv.of_page_step {s s' : HState} (p : PageId) (inv : HInv c s)
    (hp : PageInv c s'.toState p) (hfr : ∀ q, q ≠ p → Frame s.toState s'.toState q)
    (ha : ∀ t q, s'.view t (.acc t q) = true) (hhp : HPageInv c s' p)
    (hh : s'.heap = s.heap) (ho : ∀ q, q ≠ p → s'.heapOf q = s.heapOf q)
    (hs : ∀ j, SliceInv c s'.toState j) : HInv c s' :=
  ⟨⟨fun q => if e : q = p then e ▸ hp else (hfr q e).pageInv (inv.core.page q), hs, ha⟩,
   fun q => if e : q = p then e ▸ hhp else
     HPageInv.frame (hfr q e) (ho q e) (by rw [hh]) (inv.page q),
   hh ▸ inv.destroying, hh ▸ inv.main⟩

set_option hygiene false in
macro "hslices_tac" : tactic => `(tactic| (
  intro j
  apply slices_generic inv.core (j := j)
  all_goals (try simp only [HState.withCore_toState])
  all_goals (try intros)
  all_goals (try step_simp)
  all_goals grind [Loc.page]))

set_option maxHeartbeats 2000000 in
theorem hstep_delClaim {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {p : PageId}
    (h : hstep c ord s (.delClaim d p) = some o) : o.race = false ∧ HInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => hstep_frame (q := q) h (by simp [HAct.page?, hq.symm])
  simp only [hstep] at h
  split at h
  · rename_i d' hst
    split at h
    · rename_i g; obtain ⟨rfl, gm, gh⟩ := g
      have hdl := (inv.destroying _ _ hst).2
      have hq := inv.page p
      have hncl := hq.notClaimed d hst
      have pi := inv.core.page p
      have ha := inv.core.ownAcc
      obtain ⟨pinv, pres⟩ := pi.live gm
      have tna := fun x (m : x ∈ (s.page p).tf) => pinv.tf_not_allocated m
      have tlt := fun x (m : x ∈ (s.page p).tf) => pres ▸ pinv.tf_lt m
      split at h
      all_goals
        cases h
        refine ⟨by step_simp; grind [hq.freshFields d hst gm, hq.holderDel d],
          HInv.of_page_step p inv ?_ hfr ?_ ?_ rfl (fun _ _ => rfl) (by hslices_tac)⟩
        · have hff := hq.freshFields d hst gm
          have hfa := hq.freshAcc d hst gm
          have hfb := hq.freshBlk d hst gm
          have hhd := hq.holderDel d
          have hnc := hq.noClaimer d
          unpack pi; hpage_tac
        · intro t' p'; simp only [HState.withCore_toState]; step_simp; grind
        · unpackH hq; hpage_tac
    · cases h
  all_goals cases h

/-- Destroying a page frees its slices; the destroying thread has seen every
location of the page, so the slices' messages carry them. -/
theorem slices_destroy (hs : Sufficient ord) {s : HState} (inv : HInv c s) {d : Tid} {p : PageId}
    (hst : s.heap (s.heapOf p) = .destroying d) (gm : s.mode p = .abandoned) (j : Nat) :
    let js := sliceRange (s.area p).1 (s.area p).2
    let o : Out := (⟨s.toState, false⟩ : Out).touchAll d [.fields p, .hdr p]
    let o := o.rmwSlices (ord .pageFree) d js
    SliceInv c (s.withCore { o.s with
        mode := upd o.s.mode p .dead
        holder := upd o.s.holder p none
        user := upd o.s.user p (fun _ => none)
        anchor := upd o.s.anchor d (upd (o.s.anchor d) p none)
        sliceOwner := fun j => if j ∈ js then none else o.s.sliceOwner j
        pmap := fun j => if j ∈ sliceRange (s.area p).1 (s.preg p) then none else o.s.pmap j
        }).toState j := by
  intro js o o'
  have nd : s.mode p ≠ .dead := by rw [gm]; simp
  have hq := inv.page p
  have seen : ∀ l ∈ locs c p, l = .fields p ∨ l = .hdr p ∨ s.view d l = true := by
    intro l hl
    simp only [locs, pageLocs, accLocs, List.mem_append, List.mem_cons, List.mem_map,
      List.mem_range] at hl
    rcases hl with (rfl | rfl | ⟨b, hb, rfl⟩) | ⟨u, hu, rfl⟩
    · exact Or.inr (Or.inl rfl)
    · exact Or.inl rfl
    · exact Or.inr (Or.inr (hq.freshBlk d hst nd b hb))
    · exact Or.inr (Or.inr (hq.freshAcc d hst nd u hu))
  exact slices_freePage hs inv.core nd seen (by simp only [HState.withCore_toState, o', o, js]; step_simp) j

theorem hstep_delDestroy (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s)
    {d : Tid} {p : PageId}
    (h : hstep c ord s (.delDestroy d p) = some o) : o.race = false ∧ HInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => hstep_frame (q := q) h (by simp [HAct.page?, hq.symm])
  simp only [hstep] at h
  split at h
  · rename_i g; obtain ⟨hst, gh, gm⟩ := g
    cases h
    have pi := inv.core.page p
    have ha := inv.core.ownAcc
    refine ⟨by step_simp; exact pi.ownFields d gh, HInv.of_page_step p inv ?_ hfr ?_ ?_ rfl
      (fun _ _ => rfl) (fun j => slices_destroy hs inv hst gm j)⟩
    · unpack pi; hpage_tac
    · intro t' p'; simp only [HState.withCore_toState]; step_simp; grind
    · exact HPageInv.of_dead (by simp)
  · cases h

theorem hstep_delFinish {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {h : HeapId}
    (hst : hstep c ord s (.delFinish d h) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at hst
  split at hst
  · rename_i d' hdel
    split at hst
    · rename_i g; obtain ⟨rfl, gall⟩ := g
      cases hst
      have h0 := (inv.destroying _ _ hdel).1
      simp only [List.all_eq_true, List.mem_range, Bool.or_eq_true, Bool.not_eq_true',
        beq_eq_false_iff_ne, ne_eq, beq_iff_eq] at gall
      refine ⟨rfl, ⟨inv.core, fun q => ?_, fun h' d' hd => ?_, ?_⟩⟩
      · have hq := inv.page q
        by_cases e : s.heapOf q = h
        · have dead : s.mode q = .dead := by
            by_cases ql : q < c.pages
            · rcases gall q ql with n | n
              · exact absurd e n
              · exact n
            · exact hq.bound (Nat.le_of_not_lt ql)
          exact HPageInv.of_dead dead
        · exact HPageInv.frame (Frame.of_views q fun _ _ hv => hv) rfl (by simp [e]) hq
      · simp only [upd_apply] at hd
        split at hd
        · cases hd
        · exact inv.destroying h' d' hd
      · simp only [upd_apply]; split
        · rename_i e; exact absurd e.symm h0
        · exact inv.main
    · cases hst
  all_goals cases hst

/-! ## The whole model with heaps -/

/-- **Every step keeps the heap invariant and does not race**, given that a
local free decided by `xthread_id` is taken by the page's holder (discharged in
`Rimalloc.Proofs.HeapThreadId`). -/
theorem hstep_preserves (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s) {a : HAct}
    (hfl : ∀ t p b k, a = .core (.freeLocal t p b k) → s.holder p = some t)
    (h : hstep c ord s a = some o) : o.race = false ∧ HInv c o.s := by
  cases a with
  | core a => exact hstep_core hs inv (fun t p b k e => hfl t p b k (congrArg HAct.core e)) h
  | init t p hh os => exact hstep_init hs inv h
  | delStart d hh => exact hstep_delStart inv h
  | delClaim d p => exact hstep_delClaim inv h
  | delDestroy d p => exact hstep_delDestroy hs inv h
  | delFinish d hh => exact hstep_delFinish inv h

theorem hinv_init (c : Cfg) : HInv c HState.init :=
  ⟨inv_init c, fun _ => HPageInv.of_dead rfl,
    fun _ _ hd => by simp [HState.init] at hd, rfl⟩

/-- The states the model with heaps can reach. -/
inductive HReachable (c : Cfg) (ord : Orders) : HState → Prop
  | init : HReachable c ord HState.init
  | step {s : HState} {o : HOut} {a : HAct} :
      HReachable c ord s → hstep c ord s a = some o → HReachable c ord o.s

/-- **The walk's claim of an abandoned page always succeeds** under the
precondition: an abandoned or mapped page of a heap being destroyed is held
by nobody, or by the destroying thread itself. -/
theorem destroy_claim_unowned_of_inv {s : HState} (inv : HInv c s)
    {p : PageId} {d : Tid} (hd : s.heap (s.heapOf p) = .destroying d)
    (hm : s.mode p = .abandoned ∨ s.mode p = .mapped) : s.holder p = none ∨ s.holder p = some d := by
  cases hh : s.holder p with
  | none => exact Or.inl rfl
  | some t =>
    have nd : s.mode p ≠ .dead := by rcases hm with e | e <;> rw [e] <;> simp
    rcases (inv.page p).holderDel d t hd nd hh with e | e
    · exact Or.inr (by rw [e])
    · rcases hm with m | m <;> rw [m] at e <;> cases e

/-- The steps of a heap destroy walk by thread `d` over heap `h`. -/
def WalkStep (d : Tid) (h : HeapId) (a : HAct) : Prop :=
  a = .delFinish d h ∨ ∃ p, a = .delClaim d p ∨ a = .delDestroy d p ∨
    a = .core (.unmap d p) ∨ a = .core (.release d p)

/-- **The walk never gets stuck** (for both arena and OS-backed pages). While
heap `h` is being destroyed by `d`, some step of the walk is enabled: it can
always claim, unmap, or destroy a live page, or finish once no live page
remains. -/
theorem destroy_progress_of_inv {s : HState} (inv : HInv c s)
    {h : HeapId} {d : Tid} (hd : s.heap h = .destroying d) :
    ∃ a, WalkStep d h a ∧ (hstep c ord s a).isSome := by
  by_cases hex : ∃ p, p < c.pages ∧ s.heapOf p = h ∧ s.mode p ≠ .dead
  · obtain ⟨p, _, hp, hm⟩ := hex
    have hq := inv.page p
    have pi := inv.core.page p
    have hdp : s.heap (s.heapOf p) = .destroying d := by rw [hp]; exact hd
    have hhd := hq.holderDel d
    have hncl := hq.notClaimed d hdp
    have hnc := hq.noClaimer d
    cases hmode : s.mode p with
    | dead => exact absurd hmode hm
    | claimed => exact absurd hmode hncl
    | theap t =>
      refine ⟨.delClaim d p, Or.inr ⟨p, Or.inl rfl⟩, ?_⟩
      have hh := pi.theapHolder t hmode
      by_cases e : t = d
      · subst e; simp [hstep, hdp, hmode]
      · simp [hstep, hdp, hmode, hh, e]
    | abandoned =>
      cases hh : s.holder p with
      | none =>
        exact ⟨.delClaim d p, Or.inr ⟨p, Or.inl rfl⟩, by simp [hstep, hdp, hmode, hh]⟩
      | some t =>
        have := hhd t hdp hm hh
        simp only [hmode, reduceCtorEq, or_false] at this
        subst this
        exact ⟨.delDestroy t p, Or.inr ⟨p, Or.inr (Or.inl rfl)⟩,
          by simp [hstep, hdp, hmode, hh]⟩
    | mapped =>
      cases hh : s.holder p with
      | none =>
        exact ⟨.delClaim d p, Or.inr ⟨p, Or.inl rfl⟩, by simp [hstep, hdp, hmode, hh]⟩
      | some t =>
        have := hhd t hdp hm hh
        simp only [hmode, reduceCtorEq, or_false] at this
        subst this
        have hbit : s.bit p = true := by
          apply Classical.byContradiction
          intro hb
          obtain ⟨w, hw⟩ := pi.waitEnds hmode (by simpa using hb)
          exact hnc w hdp hm hw
        refine ⟨.core (.unmap t p), Or.inr ⟨p, Or.inr (Or.inr (Or.inl rfl))⟩, ?_⟩
        simp [hstep, allowed, allowed.allowedHeap, Act.page, hdp, step, hh, hmode, hbit]
  · refine ⟨.delFinish d h, Or.inl rfl, ?_⟩
    simp only [hstep, hd]
    have : ((List.range c.pages).all fun p =>
        !(s.heapOf p == h) || s.mode p == .dead) = true := by
      simp only [List.all_eq_true, List.mem_range]
      intro p hp
      by_cases e1 : s.heapOf p = h
      · by_cases e2 : s.mode p = .dead
        · simp [e2]
        · exact absurd ⟨p, hp, e1, e2⟩ hex
      · simp [e1]
    simp [this]

end Rimalloc.Model

namespace Rimalloc.Proofs

open Rimalloc.Model Rimalloc.Spec

variable {c : Cfg} {ord : Orders}

/-- What each step of the model with heaps is in the contract. -/
def HLinearizes (c : Cfg) (s : HState) : HAct → HState → Prop
  | .core a, s' => Linearizes c s.toState a s'.toState
  | .delDestroy _ p, s' =>
    Spec.Step (absL c s.toState) (.freeMany ((s.page p).allocated.map (userAt c s.toState p)))
      (absL c s'.toState)
  | _, s' => ∀ x, absL c s'.toState x ↔ absL c s.toState x

/-- **Linearizability with heaps.** Every step from a state satisfying `HInv`
is what `HLinearizes` says: `delDestroy` frees every live block of the page
(arena or OS-backed) in one contract step, and all other heap steps are
invisible. -/
theorem hlinearizes_of_inv {s : HState} (inv : HInv c s)
    {a : HAct} {o : HOut} (h : hstep c ord s a = some o) : HLinearizes c s a o.s := by
  cases a with
  | core a =>
    simp only [hstep] at h
    split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      exact linearizes_of_inv inv.core ho'
    · cases h
  | init t p hh os st n bs bo =>
    simp only [hstep] at h
    split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      exact linearizes_of_inv (a := .init t p st n bs bo) inv.core ho'
    · cases h
  | delStart d hh =>
    simp only [hstep] at h
    split at h
    · cases h; intro x; exact Iff.rfl
    · cases h
  | delFinish d hh =>
    simp only [hstep] at h
    repeat' split at h
    all_goals first | (cases h; done) | (cases h; intro x; exact Iff.rfl)
  | delClaim d p =>
    simp only [hstep] at h
    repeat' split at h
    all_goals first
      | (cases h; done)
      | (cases h
         refine stutter (fun q i => ?_) (fun q _ =>
           ⟨by simp only [HState.withCore_toState]; (try step_simp),
            by simp only [HState.withCore_toState]; (try step_simp)⟩)
         simp only [HState.withCore_toState]
         step_simp
         all_goals by_cases e : q = p
         all_goals first
           | (simp [e]; done)
           | (subst e; simp_all))
  | delDestroy d p =>
    simp only [hstep] at h
    split at h
    · rename_i g; obtain ⟨hst, gh, gm⟩ := g
      cases h
      have nd : s.mode p ≠ .dead := by rw [gm]; simp
      refine Spec.Step.freeMany (fun a ha => ?_) fun x => ?_
      · obtain ⟨b, hb, rfl⟩ := List.mem_map.1 ha
        exact ⟨p, b, nd, hb, rfl⟩
      · simp only [absL, userAt, blockAt, HState.withCore_toState, Out.rmwSlices_page,
          Out.rmwSlices_mode, Out.touchAll_page, Out.touchAll_mode, Out.rmwSlices_area,
          Out.rmwSlices_bsize, Out.touchAll_area, Out.touchAll_bsize, xsimp, upd_apply,
          List.mem_map]
        constructor
        · rintro ⟨q, i, h1, h2, rfl⟩
          have e : q ≠ p := by intro e; subst e; simp at h1
          simp only [e, ↓reduceIte] at h1 h2
          refine ⟨⟨q, i, h1, h2, rfl⟩, ?_⟩
          rintro ⟨j, hj, he⟩
          exact user_ne inv.core nd h1 hj h2 (Or.inl (Ne.symm e)) (by simpa [userAt, blockAt] using he)
        · rintro ⟨⟨q, i, h1, h2, rfl⟩, hn⟩
          have e : q ≠ p := by
            intro e; subst e; exact hn ⟨i, h2, rfl⟩
          exact ⟨q, i, by simp [e, h1], by simp [h2], rfl⟩
    · cases h

end Rimalloc.Proofs
