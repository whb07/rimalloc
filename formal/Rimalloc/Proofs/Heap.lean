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

set_option maxHeartbeats 4000000 in
/-- A step of the page protocol leaves every other page alone. -/
theorem step_frame {a : Act} (h : step c ord s a = some o) {q : PageId} (hq : q ≠ a.page) :
    Frame s o.s q := by
  have hq' := Ne.symm hq
  cases a <;> simp only [Act.page] at hq hq' <;> simp only [step] at h <;> (repeat' split at h) <;>
    first
      | (cases h; done)
      | (cases h
         constructor <;> (intros; try (cases (‹Loc›))) <;> step_simp <;> (try simp_all) <;> grind)

/-- No step of the page protocol but `init` brings a dead page to life. -/
theorem step_dead (inv : Inv c s) {a : Act} (h : step c ord s a = some o)
    (hi : ∀ t p, a ≠ .init t p) {p : PageId} (hd : s.mode p = .dead) : o.s.mode p = .dead := by
  by_cases hp : p = a.page
  · have pi := inv.page p
    have dh := pi.deadHolder hd
    have ua := pi.userAlloc
    have cl := pi.claimer
    have bm := pi.bitMapped
    simp only [Claiming] at cl
    subst hp
    cases a <;> simp only [Act.page] at * <;> simp only [step] at h <;> (repeat' split at h) <;>
      first
        | (cases h; done)
        | exact absurd rfl (hi _ _)
        | (cases h; (try step_simp) <;> grind)
  · rw [(step_frame h hp).mode]; exact hd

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

structure HInv (c : Cfg) (s : HState) : Prop where
  core : Inv c s.toState
  page : ∀ p, HPageInv c s p
  deleting : ∀ h d k, s.heap h = .deleting d k → h ≠ 0 ∧ d < c.threads
  main : s.heap 0 = .live

@[simp] theorem HState.withCore_toState (s : HState) (x : State) : (s.withCore x).toState = x := rfl
@[simp] theorem HState.withCore_heapOf (s : HState) (x : State) : (s.withCore x).heapOf = s.heapOf := rfl
@[simp] theorem HState.withCore_heap (s : HState) (x : State) : (s.withCore x).heap = s.heap := rfl

/-- A step that leaves page `q` and its heap alone keeps `q`'s heap invariant. -/
theorem HPageInv.frame {s s' : HState} {q : PageId} (f : Frame s.toState s'.toState q)
    (ho : s'.heapOf q = s.heapOf q) (hh : s'.heap (s.heapOf q) = s.heap (s.heapOf q))
    (h : HPageInv c s q) : HPageInv c s' q := by
  have cl := f.claimingP
  refine ⟨fun hb => ?_, fun hd => ?_, fun d k t hd hm hc => ?_, fun d k t hd hm hh' => ?_,
    fun d k hd hm => ?_, fun d k hd hm u hu => ?_, fun d k hd hm b hb hk => ?_⟩
  all_goals simp only [ho, hh, f.mode, f.holder, f.page] at *
  · exact h.bound hb
  · exact h.deletedDead hd
  · exact h.noClaimer d k t hd hm ((cl t).1 hc)
  · exact h.holderDel d k t hd hm hh'
  · exact ⟨f.view _ _ rfl (h.freshFields d k hd hm).1, f.view _ _ rfl (h.freshFields d k hd hm).2⟩
  · exact f.view _ _ rfl (h.freshAcc d k hd hm u hu)
  · exact f.view _ _ rfl (h.freshBlk d k hd hm b hb hk)

theorem allowed_not_init {s : HState} {a : Act} (h : allowed s a = true) : ∀ t p, a ≠ .init t p := by
  rintro t p rfl; simp [allowed] at h

/-- What a heap being deleted allows: the deleting thread takes pages out of
the bitmap and frees empty ones, and for a delete the program uses blocks. -/
theorem allowed_deleting {s : HState} {a : Act} {d : Tid} {k : Bool}
    (hst : s.heap (s.heapOf a.page) = .deleting d k) (hal : allowed s a = true) :
    (∃ p, a = .unmap d p) ∨ (∃ p, a = .release d p) ∨
    (k = false ∧ ((∃ t p b, a = .use t p b) ∨ ∃ t u p b, a = .handoff t u p b)) := by
  cases a <;> simp only [allowed, Act.page] at hal hst <;> (try simp only [hst] at hal) <;>
    simp_all

set_option maxHeartbeats 1000000 in
/-- A step of the page protocol, where the heap allows it. -/
theorem hstep_core (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s) {a : Act}
    (h : hstep c ord s (.core a) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i hal
    obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨race, cinv⟩ := step_preserves hs inv.core ho'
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
          fun d k hd => by simp [hst] at hd, fun d k hd => by simp [hst] at hd⟩
      | deleted =>
        have d0 := dead (hq.deletedDead hst)
        exact ⟨fun _ => d0, fun _ => d0, fun _ _ _ _ hm => absurd d0 hm,
          fun _ _ _ _ hm => absurd d0 hm, fun _ _ _ hm => absurd d0 hm,
          fun _ _ _ hm => absurd d0 hm, fun _ _ _ hm => absurd d0 hm⟩
      | deleting d k =>
        have pi := inv.core.page a.page
        have hb := hq.bound; have hdd := hq.deletedDead; have hnc := hq.noClaimer
        have hhd := hq.holderDel; have hff := hq.freshFields; have hfa := hq.freshAcc
        have hfb := hq.freshBlk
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
               HState.withCore_heap, Claiming]) <;> (try step_simp) <;> grind)
    · exact HPageInv.frame (step_frame ho' e) rfl rfl hq
  · cases h

set_option hygiene false in
macro "unpackH" h:ident : tactic => `(tactic| (
  obtain ⟨hbound, hdeletedDead, hnoClaimer, hholderDel, hfreshFields, hfreshAcc, hfreshBlk⟩ := $h
  simp only [Claiming] at hnoClaimer))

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
  refine ⟨this.1, fun t hlt hc => ?_⟩
  have := this.2 t hlt
  rcases hc with hc | hc <;> simp_all

theorem hstep_init (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s)
    {t : Tid} {p : PageId} {hh : HeapId}
    (h : hstep c ord s (.init t p hh) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i g; obtain ⟨g1, g2⟩ := g
    obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨race, cinv⟩ := step_preserves hs inv.core ho'
    refine ⟨race, ⟨cinv, fun q => ?_, inv.deleting, inv.main⟩⟩
    by_cases e : q = p
    · subst e
      exact ⟨fun hb => absurd g2 (Nat.not_lt.2 hb), fun hd => by simp [g1] at hd,
        fun d k t hd => by simp [g1] at hd, fun d k t hd => by simp [g1] at hd,
        fun d k hd => by simp [g1] at hd, fun d k hd => by simp [g1] at hd,
        fun d k hd => by simp [g1] at hd⟩
    · exact HPageInv.frame (s' := { s.withCore o'.s with heapOf := upd s.heapOf p hh })
        (step_frame ho' e) (by simp [e]) rfl (inv.page q)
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
    refine ⟨rfl, ⟨⟨fun q => (fr q).pageInv (inv.core.page q), fun t p => ?_⟩, fun q => ?_,
      fun h' d' k' hd => ?_, ?_⟩⟩
    · simp only [upd_apply]; split <;> simp_all [inv.core.ownAcc]
    · by_cases e : s.heapOf q = h
      · have hq := inv.page q; unpackH hq
        have pi := inv.core.page q
        refine ⟨fun hb => hbound hb, fun hd => ?_, fun d' k' t hd hm => ?_,
          fun d' k' t hd hm hh => ?_, fun d' k' hd hm => ?_, fun d' k' hd hm u hu => ?_,
          fun d' k' hd hm b hb hk => ?_⟩
        all_goals simp only [e, upd_same] at hd
        · cases hd
        all_goals (cases hd)
        all_goals have qlt : q < c.pages := Nat.lt_of_not_le fun h => hm (hbound h)
        all_goals have qs := quiescent_spec g3 qlt e hm
        · intro hc
          have := (pi.claimer t hc).1
          exact qs.2 t this hc
        · rcases qs.1 with h0 | ⟨t', ht'⟩
          · simp_all
          · have := pi.theapHolder t' ht'
            simp only at hh; rw [this] at hh; cases hh; exact Or.inr ht'
        all_goals simp [inHeap, qlt, e, hm]
      · exact HPageInv.frame (fr q) rfl (by simp [e]) (inv.page q)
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
    (hheap : s'.heap = s.heap) (hof : ∀ q, q ≠ p → s'.heapOf q = s.heapOf q) : HInv c s' := by
  refine ⟨Inv.of_step p inv.core hcore hf ha, fun q => ?_, ?_, ?_⟩
  · by_cases e : q = p
    · exact e ▸ hhp
    · exact HPageInv.frame (hf q e) (hof q e) (by rw [hheap]) (inv.page q)
  · rw [hheap]; exact inv.deleting
  · rw [hheap]; exact inv.main

macro "hframe_tac" : tactic => `(tactic| (
  intro q hq
  have hq' := Ne.symm hq
  constructor <;> (intros; try (cases (‹Loc›))) <;>
    (try simp only [HState.withCore_toState, HState.withCore_heapOf, HState.withCore_heap]) <;>
    step_simp <;> (try simp_all) <;> grind))

macro "hpage_tac" : tactic => `(tactic| (
  constructor <;> (try simp only [HState.withCore_toState, HState.withCore_heapOf,
    HState.withCore_heap, Claiming]) <;> (try step_simp) <;> grind))

set_option maxHeartbeats 2000000 in
theorem hstep_delClaim {s : HState} {o : HOut} (inv : HInv c s) {d : Tid} {p : PageId}
    (h : hstep c ord s (.delClaim d p) = some o) : o.race = false ∧ HInv c o.s := by
  simp only [hstep] at h
  split at h
  · rename_i d' k hst
    split at h
    · rename_i g; obtain ⟨rfl, gm, gh⟩ := g
      have hdl := (inv.deleting _ _ _ hst).2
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
          (fun _ _ => rfl)⟩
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
    refine ⟨by step_simp; exact (pi.ownFields d gh).1, HInv.of_page_step p inv ?_ (by hframe_tac) ?_ ?_ rfl
      (fun q e => by simp [e])⟩
    · unpack pi; hpage_tac
    · intro t' p'; simp only [HState.withCore_toState]; step_simp; grind
    · unpackH hq; constructor <;> simp [hm0, gm] <;> grind
  · cases h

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
      (fun _ _ => rfl)⟩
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
      refine ⟨rfl, ⟨inv.core, fun q => ?_, fun h' d' k' hd => ?_, ?_⟩⟩
      · have hq := inv.page q
        by_cases e : s.heapOf q = h
        · have dead : s.mode q = .dead := by
            by_cases ql : q < c.pages
            · rcases gall q ql with n | n
              · exact absurd e n
              · exact n
            · exact hq.bound (Nat.le_of_not_lt ql)
          exact ⟨fun _ => dead, fun _ => dead, fun _ _ _ _ hm => absurd dead hm,
            fun _ _ _ _ hm => absurd dead hm, fun _ _ _ hm => absurd dead hm,
            fun _ _ _ hm => absurd dead hm, fun _ _ _ hm => absurd dead hm⟩
        · have f : Frame s.toState { s with heap := upd s.heap h .deleted }.toState q := by
            constructor <;> intros <;> simp_all
          exact HPageInv.frame f rfl (by simp [e]) hq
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

/-- **Every step keeps the heap invariant and does not race.** -/
theorem hstep_preserves (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s) {a : HAct}
    (h : hstep c ord s a = some o) : o.race = false ∧ HInv c o.s := by
  cases a with
  | core a => exact hstep_core hs inv h
  | init t p hh => exact hstep_init hs inv h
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

theorem hreachable_inv (hs : Sufficient ord) {s : HState} (h : HReachable c ord s) : HInv c s := by
  induction h with
  | init => exact hinv_init c
  | step _ hst ih => exact (hstep_preserves hs ih hst).2

/-- **No reachable step races**, including every step of a heap delete or
destroy, given the precondition the model's guards state. -/
theorem hreachable_raceFree (hs : Sufficient ord) {s : HState} (h : HReachable c ord s)
    {a : HAct} {o : HOut} (hst : hstep c ord s a = some o) : o.race = false :=
  (hstep_preserves hs (hreachable_inv hs h) hst).1

/-- **The walk's claim of an abandoned page always succeeds** under the
precondition: an abandoned or mapped page of a heap being deleted is held
by nobody, or by the deleting thread itself. So mimalloc ignoring the
result of `mi_page_claim_ownership` and rimalloc treating a failed claim as
impossible (`heap_pages.rs`) agree. -/
theorem delete_claim_unowned (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {p : PageId} {d : Tid} {k : Bool} (hd : s.heap (s.heapOf p) = .deleting d k)
    (hm : s.mode p = .abandoned ∨ s.mode p = .mapped) : s.holder p = none ∨ s.holder p = some d := by
  have inv := hreachable_inv hs hr
  cases hh : s.holder p with
  | none => exact Or.inl rfl
  | some t =>
    have nd : s.mode p ≠ .dead := by rcases hm with e | e <;> rw [e] <;> simp
    rcases (inv.page p).holderDel d k t hd nd hh with e | e
    · exact Or.inr (by rw [e])
    · rcases hm with m | m <;> rw [m] at e <;> cases e

end Rimalloc.Model

namespace Rimalloc.Proofs

open Rimalloc.Model Rimalloc.Spec

variable {c : Cfg} {ord : Orders}

/-- What each step of the model with heaps is in the contract. -/
def HLinearizes (L : Layout c) (s : HState) : HAct → HState → Prop
  | .core a, s' => Linearizes L s.toState a s'.toState
  | .delDestroy _ p, s' =>
    Spec.Step (absL L s.toState) (.freeMany ((s.page p).allocated.map (L.geom p).block))
      (absL L s'.toState)
  | _, s' => ∀ x, absL L s'.toState x ↔ absL L s.toState x

/-- **Linearizability with heaps.** Every step is what `HLinearizes` says:
page-protocol steps as before, a destroy frees the page's live blocks in
one step, and every other step of a delete leaves the contract's heap
unchanged (a delete keeps all blocks live). -/
theorem hlinearizes (L : Layout c) (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {a : HAct} {o : HOut} (h : hstep c ord s a = some o) : HLinearizes L s a o.s := by
  have inv := hreachable_inv hs hr
  cases a with
  | core a =>
    simp only [hstep] at h
    split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      exact linearizes_of_inv L inv.core ho'
    · cases h
  | init t p hh =>
    simp only [hstep] at h
    split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      exact linearizes_of_inv (a := .init t p) L inv.core ho'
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
         refine stutter L fun q i => ?_
         simp only [HState.withCore_toState, Out.map_s, Out.touch_page, Out.touch_mode,
           Out.rmwTf_page, Out.rmwTf_mode, upd_apply]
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
      · simp only [absL, HState.withCore_toState, Out.rmwArena_page,
          Out.rmwArena_mode, Out.touchAll_page, Out.touchAll_mode, upd_apply, List.mem_map]
        constructor
        · rintro ⟨q, i, h1, h2, rfl⟩
          have e : q ≠ p := by intro e; subst e; simp at h1
          simp only [e, ↓reduceIte] at h1 h2
          refine ⟨⟨q, i, h1, h2, rfl⟩, ?_⟩
          rintro ⟨j, hj, he⟩
          exact L.block_ne (allocated_lt inv.core nd hj) (allocated_lt inv.core h1 h2) (Or.inl (Ne.symm e)) he
        · rintro ⟨⟨q, i, h1, h2, rfl⟩, hn⟩
          have e : q ≠ p := by
            intro e; subst e; exact hn ⟨i, h2, rfl⟩
          exact ⟨q, i, by simp [e, h1], by simp [h2], rfl⟩
    · cases h

end Rimalloc.Proofs
