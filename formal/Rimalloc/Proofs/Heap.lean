import Rimalloc.Model.Heap
import Rimalloc.Proofs.Linearize

/-!
# Heap delete and destroy are safe under their precondition

`hreachable_inv`, `hreachable_raceFree`: in the model with heaps
(`Rimalloc.Model.Heap`), every reachable step keeps the page-protocol
invariant and the heap invariant `HInv`, and none races. This holds for any
number of threads, blocks and pages, and for any orderings at least as
strong as `requiredOrders`.
-/

namespace Rimalloc.Model

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-! ## The heap invariant -/

/-- What holds of page `p` in every reachable state with heaps. While its
heap is being deleted: nobody claims it, it is held only by the deleting
thread or by the theap it was in, and the deleting thread has seen the
latest write of every location of the page, except blocks the program may
still use (only for a delete, not a destroy). -/
structure HPageInv (c : Cfg) (s : HState) (p : PageId) : Prop where
  bound : c.pages ≤ p → s.mode p = .dead
  deletedDead : s.heap (s.heapOf p) = .deleted → s.mode p = .dead
  noClaimer : ∀ d k t, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .dead →
    ¬Claiming s.toState t p
  holderDel : ∀ d k t, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .dead →
    s.holder p = some t → t = d ∨ s.mode p = .theap t
  freshFields : ∀ d k, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .dead →
    s.view d (.fields p) = true ∧ s.view d (.hdr p) = true
  freshAcc : ∀ d k, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .dead →
    ∀ u < c.threads, s.view d (.acc u p) = true
  freshBlk : ∀ d k, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .dead →
    ∀ b < c.blocks, (b ∉ (s.page p).allocated ∨ k = true) → s.view d (.blk p b) = true
  /-- A heap being deleted has no live OS page (the walk would miss it). -/
  noOS : ∀ d k, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .dead → s.os p = false
  /-- Nobody claims a page of a heap being deleted. -/
  notClaimed : ∀ d k, s.heap (s.heapOf p) = .deleting d k → s.mode p ≠ .claimed
  /-- Any page moved by a heap delete now lives in the main heap (heap 0). -/
  movedMain : ∀ h, s.movedFrom p = some h → s.heapOf p = 0

structure HInv (c : Cfg) (s : HState) : Prop where
  core : Inv c s.toState
  page : ∀ p, HPageInv c s p
  deleting : ∀ h d k, s.heap h = .deleting d k → h ≠ 0 ∧ d < c.threads
  main : s.heap 0 = .live

@[simp] theorem HState.withCore_toState (s : HState) (x : State) : (s.withCore x).toState = x := rfl
@[simp] theorem HState.withCore_heapOf (s : HState) (x : State) : (s.withCore x).heapOf = s.heapOf := rfl
@[simp] theorem HState.withCore_heap (s : HState) (x : State) : (s.withCore x).heap = s.heap := rfl
@[simp] theorem HState.withCore_os (s : HState) (x : State) : (s.withCore x).os = s.os := rfl
@[simp] theorem HState.withCore_movedFrom (s : HState) (x : State) : (s.withCore x).movedFrom = s.movedFrom := rfl

/-- A step that leaves page `q` and its heap alone keeps `q`'s heap invariant. -/
theorem HPageInv.frame {s s' : HState} {q : PageId} (f : Frame s.toState s'.toState q)
    (ho : s'.heapOf q = s.heapOf q) (hh : s'.heap (s.heapOf q) = s.heap (s.heapOf q))
    (hos : s'.os q = s.os q) (hmf : s'.movedFrom q = s.movedFrom q) (h : HPageInv c s q) :
    HPageInv c s' q := by
  have cl := f.claimingP
  refine ⟨fun hb => ?_, fun hd => ?_, fun d k t hd hm hc => ?_, fun d k t hd hm hh' => ?_,
    fun d k hd hm => ?_, fun d k hd hm u hu => ?_, fun d k hd hm b hb hk => ?_,
    fun d k hd hm => ?_, fun d k hd => ?_, fun h' hm' => ?_⟩
  all_goals simp only [ho, hh, hos, hmf, f.mode, f.holder, f.page] at *
  · exact h.bound hb
  · exact h.deletedDead hd
  · exact h.noClaimer d k t hd hm ((cl t).1 hc)
  · exact h.holderDel d k t hd hm hh'
  · exact ⟨f.view _ _ rfl (h.freshFields d k hd hm).1, f.view _ _ rfl (h.freshFields d k hd hm).2⟩
  · exact f.view _ _ rfl (h.freshAcc d k hd hm u hu)
  · exact f.view _ _ rfl (h.freshBlk d k hd hm b hb hk)
  · exact h.noOS d k hd hm
  · exact h.notClaimed d k hd
  · exact h.movedMain h' hm'

theorem allowed_not_init {s : HState} {a : Act} (h : allowed s a = true) :
    ∀ t p st n bs bo, a ≠ .init t p st n bs bo := by
  rintro t p st n bs bo rfl; simp [allowed] at h

/-- What a heap being deleted allows: the deleting thread takes pages out of
the bitmap and frees empty ones, and for a delete the program uses blocks. -/
theorem allowed_deleting {s : HState} {a : Act} {d : Tid} {k : Bool}
    (hst : s.heap (s.heapOf a.page) = .deleting d k) (hal : allowed s a = true) :
    (∃ p, a = .unmap d p) ∨ (∃ p, a = .release d p) ∨
    (k = false ∧ ((∃ t p b, a = .use t p b) ∨ ∃ t u p b, a = .handoff t u p b)) := by
  cases a <;> simp only [allowed, allowed.allowedHeap, Act.page] at hal hst <;>
    (try simp only [hst] at hal) <;> simp_all

set_option maxHeartbeats 1000000 in
/-- A step of the page protocol, where the heap allows it. -/
theorem hstep_core (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s) {a : Act}
    (hfl : ∀ t p b k, a = .freeLocal t p b k → s.holder p = some t)
    (h : hstep c ord s (.core a) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i hal
    obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨race, cinv⟩ := step_preserves hs inv.core hfl ho'
    refine ⟨race, ⟨cinv, fun q => ?_, inv.deleting, inv.main⟩⟩
    have hq := inv.page q
    by_cases e : q = a.page
    · subst e
      have dead := step_dead inv.core ho' (allowed_not_init hal) (p := a.page)
      cases hst : s.heap (s.heapOf a.page) with
      | live =>
        exact ⟨fun hb => by simp only [HState.withCore_toState]; exact dead (hq.bound hb),
          fun hd => by simp [hst] at hd, fun d k t hd => by simp [hst] at hd,
          fun d k t hd => by simp [hst] at hd, fun d k hd => by simp [hst] at hd,
          fun d k hd => by simp [hst] at hd, fun d k hd => by simp [hst] at hd,
          fun d k hd => by simp [hst] at hd, fun d k hd => by simp [hst] at hd,
          hq.movedMain⟩
      | deleted =>
        have d0 := dead (hq.deletedDead hst)
        exact ⟨fun _ => d0, fun _ => d0, fun _ _ _ _ hm => absurd d0 hm,
          fun _ _ _ _ hm => absurd d0 hm, fun _ _ _ hm => absurd d0 hm,
          fun _ _ _ hm => absurd d0 hm, fun _ _ _ hm => absurd d0 hm,
          fun _ _ _ hm => absurd d0 hm, fun _ _ hd => by simp [hst] at hd,
          hq.movedMain⟩
      | deleting d k =>
        have pi := inv.core.page a.page
        have hb := hq.bound; have hdd := hq.deletedDead; have hnc := hq.noClaimer
        have hhd := hq.holderDel; have hff := hq.freshFields; have hfa := hq.freshAcc
        have hfb := hq.freshBlk; have hos := hq.noOS; have hncl := hq.notClaimed
        have hmv := hq.movedMain
        have ua := pi.userAlloc
        simp only [Claiming] at hnc
        rcases allowed_deleting hst hal with ⟨p, rfl⟩ | ⟨p, rfl⟩ | ⟨hk, ⟨t, p, b, rfl⟩ | ⟨t, u, p, b, rfl⟩⟩
        all_goals simp only [Act.page] at *
        all_goals simp only [step] at ho'
        all_goals (repeat' split at ho')
        all_goals first
          | (cases ho'; done)
          | (cases ho'
             constructor <;> (try simp only [HState.withCore_toState, HState.withCore_heapOf,
               HState.withCore_heap, HState.withCore_os, HState.withCore_movedFrom, Claiming]) <;>
               (try step_simp) <;> grind)
    · exact HPageInv.frame (step_frame ho' e) rfl rfl rfl rfl hq
  · cases h

set_option hygiene false in
macro "unpackH" h:ident : tactic => `(tactic| (
  obtain ⟨hbound, hdeletedDead, hnoClaimer, hholderDel, hfreshFields, hfreshAcc, hfreshBlk,
    hnoOS, hnotClaimed, hmovedMain⟩ := $h
  simp only [Claiming] at hnoClaimer))

theorem quiescent_spec {s : HState} {h : HeapId} (hq : quiescent c s h = true) {p : PageId}
    (hp : p < c.pages) (hh : s.heapOf p = h) (hm : s.mode p ≠ .dead) :
    s.os p = false ∧ (s.holder p = none ∨ ∃ t, s.mode p = .theap t) ∧
    ∀ t < c.threads, ¬(s.pc t = .claiming p ∨ s.pc t = .rearm p) := by
  simp only [quiescent, List.all_eq_true, List.mem_range] at hq
  have := hq p hp
  have ht : (s.mode p).isTheap = true ↔ ∃ t, s.mode p = .theap t := by
    cases s.mode p <;> simp [Mode.isTheap]
  have hm' : (s.mode p != Mode.dead) = true := by simp [hm]
  simp only [hh, hm', beq_self_eq_true, Bool.true_and, Bool.not_true, Bool.false_or,
    Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq, ht, List.all_eq_true, List.mem_range,
    Bool.not_eq_true', Bool.or_eq_false_iff] at this
  refine ⟨this.1.1.1, this.1.1.2, fun t hlt hc => ?_⟩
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
    refine ⟨race, ⟨cinv, fun q => ?_, inv.deleting, inv.main⟩⟩
    by_cases e : q = p
    · subst e
      exact ⟨fun hb => absurd g2 (Nat.not_lt.2 hb), fun hd => by simp [g1] at hd,
        fun d k t hd => by simp [g1] at hd, fun d k t hd => by simp [g1] at hd,
        fun d k hd => by simp [g1] at hd, fun d k hd => by simp [g1] at hd,
        fun d k hd => by simp [g1] at hd, fun d k hd => by simp [g1] at hd,
        fun d k hd => by simp [g1] at hd, fun _ hm => by simp at hm⟩
    · exact HPageInv.frame
        (s' := { s.withCore o'.s with
          heapOf := upd s.heapOf p hh, os := upd s.os p os,
          movedFrom := upd s.movedFrom p none })
        (step_frame ho' e) (by simp [e]) rfl (by simp [e]) (by simp [e]) (inv.page q)
  · cases h

theorem hstep_delStart {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {h : HeapId} {k : Bool}
    (hst : hstep c ord s (.delStart d h k) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at hst
  split at hst
  · rename_i g; obtain ⟨g0, g1, g2, g3⟩ := g
    cases hst
    have fr : ∀ q, Frame s.toState { s with
        heap := upd s.heap h (.deleting d k)
        view := upd s.view d (fun l => s.view d l || inHeap c s h l) }.toState q := by
      intro q
      constructor <;> (intros; try (cases (‹Loc›))) <;> (try simp_all [upd_apply, ite_app]) <;> grind
    refine ⟨rfl, ⟨⟨fun q => (fr q).pageInv (inv.core.page q),
      fun j => ⟨(inv.core.slice j).owner, (inv.core.slice j).cover, (inv.core.slice j).last,
        (inv.core.slice j).free, (inv.core.slice j).reg⟩, fun t p => ?_⟩,
      fun q => ?_, fun h' d' k' hd => ?_, ?_⟩⟩
    · simp only [upd_apply]; split <;> simp_all [inv.core.ownAcc]
    · by_cases e : s.heapOf q = h
      · have hq := inv.page q; unpackH hq
        have pi := inv.core.page q
        have live : ∀ d' k', HeapState.deleting d' k' = HeapState.deleting d k → s.mode q ≠ .dead →
            q < c.pages ∧ s.os q = false ∧ (s.holder q = none ∨ ∃ t, s.mode q = .theap t) ∧
            ∀ t < c.threads, ¬(s.pc t = .claiming q ∨ s.pc t = .rearm q) := by
          intro d' k' _ hm
          have qlt : q < c.pages := Nat.lt_of_not_le fun h => hm (hbound h)
          exact ⟨qlt, quiescent_spec g3 qlt e hm⟩
        have notCl : s.mode q ≠ .claimed := by
          intro hc
          have hm : s.mode q ≠ .dead := by rw [hc]; simp
          obtain ⟨_, _, hh0, _⟩ := live d k rfl hm
          have := pi.claimedHolder hc
          rcases hh0 with h0 | ⟨t', ht'⟩
          · exact this h0
          · rw [hc] at ht'; cases ht'
        refine ⟨fun hb => hbound hb, fun hd => by simp [e] at hd, ?_, ?_, ?_, ?_, ?_, ?_, ?_,
          hmovedMain⟩
        · intro d' k' t hd hm hc
          simp only [e, upd_same] at hd; cases hd
          obtain ⟨_, _, _, qc⟩ := live d k rfl hm
          exact qc t (pi.claimer t hc).1 hc
        · intro d' k' t hd hm hh
          simp only [e, upd_same] at hd; cases hd
          obtain ⟨_, _, qh, _⟩ := live d k rfl hm
          rcases qh with h0 | ⟨t', ht'⟩
          · simp_all
          · have := pi.theapHolder t' ht'
            simp only at hh; rw [this] at hh; cases hh; exact Or.inr ht'
        · intro d' k' hd hm
          simp only [e, upd_same] at hd; cases hd
          obtain ⟨qlt, _, _, _⟩ := live d k rfl hm
          simp [inHeap, qlt, e, hm]
        · intro d' k' hd hm u hu
          simp only [e, upd_same] at hd; cases hd
          obtain ⟨qlt, _, _, _⟩ := live d k rfl hm
          simp [inHeap, qlt, e, hm]
        · intro d' k' hd hm b hb hk
          simp only [e, upd_same] at hd; cases hd
          obtain ⟨qlt, _, _, _⟩ := live d k rfl hm
          simp [inHeap, qlt, e, hm]
        · intro d' k' hd hm
          simp only [e, upd_same] at hd; cases hd
          exact (live d k rfl hm).2.1
        · intro d' k' hd
          simp only [e, upd_same] at hd; cases hd
          exact notCl
      · exact HPageInv.frame (fr q) rfl (by simp [e]) rfl rfl (inv.page q)
    · simp only [upd_apply] at hd
      split at hd
      · rename_i e; subst e; cases hd; exact ⟨g0, g2⟩
      · exact inv.deleting h' d' k' hd
    · simp only [upd_apply]; split
      · rename_i e; exact absurd e.symm g0
      · exact inv.main
  · cases hst

/-- A heap step on page `p` keeps the invariant if it keeps page `p`'s and
leaves every other page and every heap's state alone. -/
theorem HInv.of_page_step {s s' : HState} (p : PageId) (inv : HInv c s)
    (hcore : PageInv c s'.toState p) (hf : ∀ q, q ≠ p → Frame s.toState s'.toState q)
    (ha : ∀ t p, s'.view t (.acc t p) = true) (hhp : HPageInv c s' p)
    (hheap : s'.heap = s.heap) (hof : ∀ q, q ≠ p → s'.heapOf q = s.heapOf q)
    (hos : ∀ q, q ≠ p → s'.os q = s.os q)
    (hmf : ∀ q, q ≠ p → s'.movedFrom q = s.movedFrom q)
    (hsl : ∀ j, SliceInv c s'.toState j) : HInv c s' := by
  have pi := Inv.of_step p inv.core hcore hf ha
  refine ⟨⟨pi.page, hsl, pi.ownAcc⟩, fun q => ?_, ?_, ?_⟩
  · by_cases e : q = p
    · exact e ▸ hhp
    · exact HPageInv.frame (hf q e) (hof q e) (by rw [hheap]) (hos q e) (hmf q e) (inv.page q)
  · rw [hheap]; exact inv.deleting
  · rw [hheap]; exact inv.main

set_option hygiene false in
macro "hslices_tac" : tactic => `(tactic| (
  intro j
  refine slices_generic inv.core ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ j
  all_goals (try simp only [HState.withCore_toState, HState.withCore_heapOf, HState.withCore_heap,
    HState.withCore_os, HState.withCore_movedFrom])
  all_goals (try intros)
  all_goals (try step_simp)
  all_goals grind [Loc.page]))

macro "hframe_tac" : tactic => `(tactic| (
  intro q hq
  have hq' := Ne.symm hq
  constructor <;> (intros; try (cases (‹Loc›))) <;>
    (try simp only [HState.withCore_toState, HState.withCore_heapOf, HState.withCore_heap,
      HState.withCore_os, HState.withCore_movedFrom]) <;>
    step_simp <;> (try simp_all) <;> grind))

macro "hpage_tac" : tactic => `(tactic| (
  constructor <;> (try simp only [HState.withCore_toState, HState.withCore_heapOf,
    HState.withCore_heap, HState.withCore_os, HState.withCore_movedFrom, Claiming]) <;>
    (try step_simp) <;> grind))

theorem hq_notClaimed_helper {s : HState} (inv : HInv c s) {p : PageId} {d : Tid} {k : Bool}
    (hst : s.heap (s.heapOf p) = .deleting d k) : s.mode p ≠ .claimed :=
  (inv.page p).notClaimed d k hst

set_option maxHeartbeats 2000000 in
theorem hstep_delClaim {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {p : PageId}
    (h : hstep c ord s (.delClaim d p) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i d' k hst
    split at h
    · rename_i g; obtain ⟨rfl, gm, gos, gh⟩ := g
      have hdl := (inv.deleting _ _ _ hst).2
      have hncl := hq_notClaimed_helper inv hst
      have hq := inv.page p
      have pi := inv.core.page p
      have ha := inv.core.ownAcc
      have hff := hq.freshFields d k hst gm
      have hfa := hq.freshAcc d k hst gm
      have hfb := hq.freshBlk d k hst gm
      have hhd := hq.holderDel d k
      have hnc := hq.noClaimer d k
      obtain ⟨pinv, pres⟩ := pi.live gm
      have tna := fun x (m : x ∈ (s.page p).tf) => pinv.tf_not_allocated m
      have tlt := fun x (m : x ∈ (s.page p).tf) => pres ▸ pinv.tf_lt m
      have hst' := hst
      split at h
      all_goals
        cases h
        refine ⟨by step_simp; grind, HInv.of_page_step p inv ?_ (by hframe_tac) ?_ ?_ rfl
          (fun _ _ => rfl) (fun _ _ => rfl) (fun _ _ => rfl) (by hslices_tac)⟩
        · unpack pi; hpage_tac
        · intro t' p'; simp only [HState.withCore_toState]; step_simp; grind
        · unpackH hq; hpage_tac
    · cases h
  all_goals cases h

theorem hstep_delMove {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {p : PageId}
    (h : hstep c ord s (.delMove d p) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i g; obtain ⟨hst, gh, gm⟩ := g
    cases h
    have hq := inv.page p
    have pi := inv.core.page p
    have ha := inv.core.ownAcc
    have hm0 := inv.main
    have gnd : s.mode p ≠ .dead := by rw [gm]; simp
    refine ⟨by step_simp; exact (pi.ownFields d gh).1, HInv.of_page_step p inv ?_ (by hframe_tac) ?_ ?_ rfl
      (fun q e => by simp [e]) (fun _ _ => rfl) (fun q e => by simp [e]) (by hslices_tac)⟩
    · unpack pi; hpage_tac
    · intro t' p'; simp only [HState.withCore_toState]; step_simp; grind
    · unpackH hq; constructor <;> simp [hm0, gm] <;> grind
  · cases h

/-- Destroying a page frees its slices; the deleting thread has seen every
location of the page, so the slices' messages carry them. -/
theorem slices_destroy (hs : Sufficient ord) {s : HState} (inv : HInv c s) {d : Tid} {p : PageId}
    (hst : s.heap (s.heapOf p) = .deleting d true) (gh : s.holder p = some d)
    (gm : s.mode p = .abandoned) (j : Nat) :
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
  have hR : (ord .pageFree).rel = true := hs.rel rfl
  intro js o o'
  have nd : s.mode p ≠ .dead := by rw [gm]; simp
  have hq := inv.page p
  have si := inv.core.slice j
  have seen : ∀ l ∈ locs c p, l = .fields p ∨ l = .hdr p ∨ s.view d l = true := by
    intro l hl
    simp only [locs, pageLocs, accLocs, List.mem_append, List.mem_cons, List.mem_map,
      List.mem_range] at hl
    rcases hl with (rfl | rfl | ⟨b, hb, rfl⟩) | ⟨u, hu, rfl⟩
    · exact Or.inr (Or.inl rfl)
    · exact Or.inl rfl
    · exact Or.inr (Or.inr (hq.freshBlk d true hst nd b hb (Or.inr rfl)))
    · exact Or.inr (Or.inr (hq.freshAcc d true hst nd u hu))
  refine ⟨fun q hq' => ?_, fun q hq' hj => ?_, fun q hq' => ?_, fun hf q hq' => ?_, fun q => ?_⟩
  rotate_left 4
  · have := reg_release inv.core nd j q
    simp only [HState.withCore_toState, o', o]; step_simp; simpa [upd_apply] using this
  all_goals simp only [HState.withCore_toState, o', o] at * <;> step_simp_all
  · split at hq'
    · cases hq'
    · rename_i hj
      obtain ⟨h1, h2, h3⟩ := si.owner q hq'
      have qp : q ≠ p := by intro e; subst e; exact hj h2
      simp [qp, h1, h2, h3]
  · by_cases e : q = p
    · subst e; simp at hq'
    · have h1 : s.mode q ≠ .dead := by simpa [e] using hq'
      have := si.cover q h1 hj
      have hj' : j ∉ js := by
        intro m
        have hp' := si.cover p nd m
        rw [this] at hp'
        cases hp'; exact e rfl
      simp [hj', this]
  · exact si.last q hq'
  · by_cases hj : j ∈ js
    · have own := si.cover p nd hj
      have := (si.owner p own).2.2
      rw [this] at hq'; cases hq'
      refine ⟨by simp, fun l hl => ?_⟩
      simp only [hj, hR, true_and, ↓reduceIte]
      rcases seen l hl with rfl | rfl | e <;> simp_all
    · simp only [hj, ↓reduceIte] at hf
      obtain ⟨h1, h2⟩ := si.free hf q hq'
      have qp : q ≠ p := by intro e; subst e; exact nd h1
      refine ⟨by simp [qp, h1], fun l hl => ?_⟩
      have lp := mem_pageLocs hl
      have hfp : l ≠ .fields p := by intro e; subst e; exact qp lp.symm
      have hhp : l ≠ .hdr p := by intro e; subst e; exact qp lp.symm
      simp [hj, hfp, hhp, h2 l hl]

theorem hstep_delDestroy (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s)
    {d : Tid} {p : PageId}
    (h : hstep c ord s (.delDestroy d p) = some o) : o.race = false ∧ HInv c o.s := by
  have hR : (ord .pageFree).rel = true := hs.rel rfl
  simp only [hstep] at h
  split at h
  · rename_i g; obtain ⟨hst, gh, gm⟩ := g
    cases h
    have hq := inv.page p
    have pi := inv.core.page p
    have ha := inv.core.ownAcc
    have gnd : s.mode p ≠ .dead := by rw [gm]; simp
    have hff := hq.freshFields d true hst gnd
    have hfa := hq.freshAcc d true hst gnd
    have hfb := hq.freshBlk d true hst gnd
    have hhd := hq.holderDel d true
    have hnc := hq.noClaimer d true
    refine ⟨by step_simp; exact pi.ownFields d gh, HInv.of_page_step p inv ?_ (by hframe_tac) ?_ ?_ rfl
      (fun _ _ => rfl) (fun _ _ => rfl) (fun _ _ => rfl) (fun j => slices_destroy hs inv hst gh gm j)⟩
    · unpack pi; hpage_tac
    · intro t' p'; simp only [HState.withCore_toState]; step_simp; grind
    · unpackH hq; hpage_tac
  · cases h

theorem hstep_delFinish {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {h : HeapId}
    (hst : hstep c ord s (.delFinish d h) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at hst
  split at hst
  · rename_i d' k hdel
    split at hst
    · rename_i g; obtain ⟨rfl, gall⟩ := g
      cases hst
      have h0 := (inv.deleting _ _ _ hdel).1
      simp only [List.all_eq_true, List.mem_range, Bool.or_eq_true, Bool.not_eq_true',
        beq_eq_false_iff_ne, ne_eq, beq_iff_eq] at gall
      -- every thread now has seen what the deleting thread has seen
      have fr : ∀ q, Frame s.toState { s with
          heap := upd s.heap h .deleted
          view := fun u => (s.view u).join (s.view d) }.toState q := by
        intro q
        constructor <;> intros <;> simp_all [View.join_apply]
      have core : Inv c { s with
          heap := upd s.heap h .deleted
          view := fun u => (s.view u).join (s.view d) }.toState :=
        ⟨fun q => (fr q).pageInv (inv.core.page q),
          fun j => ⟨(inv.core.slice j).owner, (inv.core.slice j).cover, (inv.core.slice j).last,
            (inv.core.slice j).free, (inv.core.slice j).reg⟩,
          fun t p => by simp [View.join_apply, inv.core.ownAcc]⟩
      refine ⟨rfl, ⟨core, fun q => ?_, fun h' d' k' hd => ?_, ?_⟩⟩
      · have hq := inv.page q
        by_cases e : s.heapOf q = h
        · have dead : s.mode q = .dead := by
            by_cases ql : q < c.pages
            · rcases gall q ql with (n | n) | n
              · exact absurd e n
              · exact n
              · apply Classical.byContradiction
                intro hm
                have := hq.noOS _ _ (by rw [e]; exact hdel) hm
                simp [this] at n
            · exact hq.bound (Nat.le_of_not_lt ql)
          exact ⟨fun _ => dead, fun _ => dead, fun _ _ _ _ hm => absurd dead hm,
            fun _ _ _ _ hm => absurd dead hm, fun _ _ _ hm => absurd dead hm,
            fun _ _ _ hm => absurd dead hm, fun _ _ _ hm => absurd dead hm,
            fun _ _ _ hm => absurd dead hm, fun _ _ hd => by simp [e] at hd,
            hq.movedMain⟩
        · exact HPageInv.frame (fr q) rfl (by simp [e]) rfl rfl hq
      · simp only [upd_apply] at hd
        split at hd
        · cases hd
        · exact inv.deleting h' d' k' hd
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
  | delStart d hh k => exact hstep_delStart inv h
  | delClaim d p => exact hstep_delClaim inv h
  | delMove d p => exact hstep_delMove inv h
  | delDestroy d p => exact hstep_delDestroy hs inv h
  | delFinish d hh => exact hstep_delFinish inv h

theorem hinv_init (c : Cfg) : HInv c HState.init := by
  refine ⟨inv_init c, fun p => ?_, fun h d k hd => by simp [HState.init] at hd, rfl⟩
  constructor <;> intros <;> simp_all [HState.init, State.init]

/-- The states the model with heaps can reach. -/
inductive HReachable (c : Cfg) (ord : Orders) : HState → Prop
  | init : HReachable c ord HState.init
  | step {s : HState} {o : HOut} {a : HAct} :
      HReachable c ord s → hstep c ord s a = some o → HReachable c ord o.s

/-- **The walk's claim of an abandoned page always succeeds** under the
precondition: an abandoned or mapped page of a heap being deleted is held
by nobody, or by the deleting thread itself. -/
theorem delete_claim_unowned_of_inv {s : HState} (inv : HInv c s)
    {p : PageId} {d : Tid} {k : Bool} (hd : s.heap (s.heapOf p) = .deleting d k)
    (hm : s.mode p = .abandoned ∨ s.mode p = .mapped) : s.holder p = none ∨ s.holder p = some d := by
  cases hh : s.holder p with
  | none => exact Or.inl rfl
  | some t =>
    have nd : s.mode p ≠ .dead := by rcases hm with e | e <;> rw [e] <;> simp
    rcases (inv.page p).holderDel d k t hd nd hh with e | e
    · exact Or.inr (by rw [e])
    · rcases hm with m | m <;> rw [m] at e <;> cases e

/-- The steps of a heap walk by thread `d` over heap `h`. -/
def WalkStep (d : Tid) (h : HeapId) (a : HAct) : Prop :=
  a = .delFinish d h ∨ ∃ p, a = .delClaim d p ∨ a = .delMove d p ∨ a = .delDestroy d p ∨
    a = .core (.unmap d p) ∨ a = .core (.release d p)

/-- **The walk never gets stuck.** While heap `h` is being deleted by `d`,
some step of the walk is enabled: it can always claim, unmap, move, destroy
or free a page it has not finished, or finish. -/
theorem delete_progress_of_inv {s : HState} (inv : HInv c s)
    {h : HeapId} {d : Tid} {k : Bool} (hd : s.heap h = .deleting d k) :
    ∃ a, WalkStep d h a ∧ (hstep c ord s a).isSome := by
  by_cases hex : ∃ p, p < c.pages ∧ s.heapOf p = h ∧ s.mode p ≠ .dead ∧ s.os p = false
  · obtain ⟨p, _, hp, hm, hos⟩ := hex
    have hq := inv.page p
    have pi := inv.core.page p
    have hdp : s.heap (s.heapOf p) = .deleting d k := by rw [hp]; exact hd
    have hhd := hq.holderDel d k
    have hncl := hq.notClaimed d k hdp
    have hnc := hq.noClaimer d k
    have dl := (inv.deleting _ _ _ hd).2
    cases hmode : s.mode p with
    | dead => exact absurd hmode hm
    | claimed => exact absurd hmode hncl
    | theap t =>
      refine ⟨.delClaim d p, Or.inr ⟨p, Or.inl rfl⟩, ?_⟩
      have hh := pi.theapHolder t hmode
      by_cases e : t = d
      · subst e; simp [hstep, hdp, hmode, hos]
      · simp [hstep, hdp, hmode, hos, hh, e]
    | abandoned =>
      cases hh : s.holder p with
      | none =>
        exact ⟨.delClaim d p, Or.inr ⟨p, Or.inl rfl⟩, by simp [hstep, hdp, hmode, hos, hh]⟩
      | some t =>
        have := hhd t hdp hm hh
        simp only [hmode, reduceCtorEq, or_false] at this
        subst this
        cases k with
        | false => exact ⟨.delMove t p, Or.inr ⟨p, Or.inr (Or.inl rfl)⟩, by simp [hstep, hdp, hmode, hh]⟩
        | true => exact ⟨.delDestroy t p, Or.inr ⟨p, Or.inr (Or.inr (Or.inl rfl))⟩,
            by simp [hstep, hdp, hmode, hh]⟩
    | mapped =>
      cases hh : s.holder p with
      | none =>
        exact ⟨.delClaim d p, Or.inr ⟨p, Or.inl rfl⟩, by simp [hstep, hdp, hmode, hos, hh]⟩
      | some t =>
        have := hhd t hdp hm hh
        simp only [hmode, reduceCtorEq, or_false] at this
        subst this
        have hbit : s.bit p = true := by
          apply Classical.byContradiction
          intro hb
          obtain ⟨w, hw⟩ := pi.waitEnds hmode (by simpa using hb)
          exact hnc w hdp hm hw
        refine ⟨.core (.unmap t p), Or.inr ⟨p, Or.inr (Or.inr (Or.inr (Or.inl rfl)))⟩, ?_⟩
        simp [hstep, allowed, allowed.allowedHeap, Act.page, hdp, step, hh, hmode, hbit]
  · refine ⟨.delFinish d h, Or.inl rfl, ?_⟩
    simp only [hstep, hd]
    have : ((List.range c.pages).all fun p =>
        !(s.heapOf p == h) || s.mode p == .dead || s.os p) = true := by
      simp only [List.all_eq_true, List.mem_range]
      intro p hp
      by_cases e1 : s.heapOf p = h
      · by_cases e2 : s.mode p = .dead
        · simp [e2]
        · cases e3 : s.os p
          · exact absurd ⟨p, hp, e1, e2, e3⟩ hex
          · simp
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
is what `HLinearizes` says. -/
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
  | delStart d hh k =>
    simp only [hstep] at h
    split at h
    · cases h; intro x; exact Iff.rfl
    · cases h
  | delFinish d hh =>
    simp only [hstep] at h
    repeat' split at h
    all_goals first | (cases h; done) | (cases h; intro x; exact Iff.rfl)
  | delMove d p =>
    simp only [hstep] at h
    split at h
    · cases h; intro x; exact Iff.rfl
    · cases h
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
