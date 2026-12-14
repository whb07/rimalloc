import Rimalloc.Proofs.Heap
import Rimalloc.Proofs.ThreadId

/-!
# The thread-id word with heap destroy (`rimalloc` v2)

`mi_heap_destroy` detaches pages from other threads' theaps and writes
"abandoned" into their thread-id words before destroying them. Those threads
have not seen that write, which is harmless because:

* while the destroy is in progress, the heap precondition forbids frees into
  that heap (unrelated heaps are completely unaffected);
* once `delFinish` completes, every page of the destroyed heap — arena and
  OS-backed alike — is dead, so no post-destroy synchronisation barrier is
  needed to make `hfree_local_owner` hold on every remaining live page.

In the invariant, a stale owner write may be overwritten by a write on an
already-dead born page or on a page of a heap currently being destroyed
(`XWit`).
-/

namespace Rimalloc.Proofs

open Rimalloc.Model

variable {c : Cfg} {ord : Orders}

/-- Stale-id witnesses: either the page was already born and destroyed/released
(`born = true ∧ mode = .dead`, so no thread can ever free into it again), or
it belongs to a heap currently being destroyed and its destroying thread has
seen the write. Every live page of every non-destroying heap carries no witness. -/
def XWit (s : HState) (l : Loc) : Prop :=
  ∃ p j, l = .xw p j ∧ ((s.born p = true ∧ s.mode p = .dead) ∨
    ∃ h d, s.heap h = .destroying d ∧ s.heapOf p = h ∧ s.view d l = true ∧ j < (s.xhist p).length)

/-- A non-`init` step of the page protocol keeps `XWit`. -/
theorem XWit.core {s : HState} {a : Act} {o' : Out} (inv : Inv c s.toState)
    (hi : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) (ho' : step c ord s.toState a = some o')
    (l : Loc) (w : XWit s l) : XWit (s.withCore o'.s) l := by
  obtain ⟨p, j, rfl, hp⟩ := w
  refine ⟨p, j, rfl, ?_⟩
  rcases hp with ⟨hb, hd⟩ | ⟨h, d, e, hof, v, hj⟩
  · have hne : p ≠ a.page := fun eq => step_live inv ho' hi (eq ▸ hd)
    have fr := step_frame ho' hne
    exact Or.inl ⟨fr.born ▸ hb, fr.mode ▸ hd⟩
  · have hm := step_xmono ho'
    exact Or.inr ⟨h, d, e, hof, hm.2 d p j hj v, Nat.lt_of_lt_of_le hj (hm.1 p)⟩

set_option hygiene false in
/-- A heap walk step keeps `XWit`. -/
macro "xwit_tac" : tactic => `(tactic| (
  rintro l ⟨r, j, rfl, hr⟩
  refine ⟨r, j, rfl, ?_⟩
  rcases hr with ⟨hb, hd⟩ | ⟨h', d', e, hof, v, hj⟩
  · exact Or.inl ⟨by simp only [HState.withCore_toState]; step_simp; exact hb,
      by simp only [HState.withCore_toState]; step_simp; grind⟩
  · exact Or.inr ⟨h', d', e, hof,
      by simp only [HState.withCore_toState]; step_simp <;> (try simp_all) <;> grind,
      by simp only [HState.withCore_toState]; step_simp <;> (try simp_all) <;> grind⟩))

set_option maxHeartbeats 1000000 in
/-- **Every step with heaps keeps the thread-id words' invariant.** -/
theorem hxpage_step (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s)
    (xi : ∀ p, XPage c s.toState (XWit s) p) {a : HAct} (h : hstep c ord s a = some o) :
    ∀ p, XPage c o.s.toState (XWit o.s) p := by
  cases a with
  | core a =>
    simp only [hstep] at h
    split at h
    · rename_i hal
      obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      intro p
      exact xpage_step hs inv.core xi (XWit.core inv.core (allowed_not_init hal) ho') ho' p
    · cases h
  | init t p hh os st n bs bo =>
    simp only [hstep] at h
    split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      have hborn : s.born p = false := by
        simp only [step] at ho'; split at ho'
        · rename_i g; exact g.2.1
        · cases ho'
      have hxh0 : (s.xhist p).length = 0 := by rw [(xi p).unborn hborn]; rfl
      intro q
      refine xpage_step hs inv.core xi (fun l w => ?_) ho' q
      obtain ⟨r, j, rfl, hr⟩ := w
      have ne : r ≠ p := by
        intro er; subst er
        rcases hr with ⟨hb, _⟩ | ⟨_, _, _, _, _, hj⟩
        · rw [hborn] at hb; cases hb
        · omega
      have fr := step_frame ho' ne
      have hm := step_xmono ho'
      refine ⟨r, j, rfl, ?_⟩
      rcases hr with ⟨hb, hd⟩ | ⟨h', d', e, hof, v, hj⟩
      · exact Or.inl ⟨fr.born ▸ hb, fr.mode ▸ hd⟩
      · exact Or.inr ⟨h', d', e, by simp [ne, hof], hm.2 d' r j hj v,
          Nat.lt_of_lt_of_le hj (hm.1 r)⟩
    · cases h
  | delStart d hh =>
    simp only [hstep] at h
    split at h
    · rename_i g; obtain ⟨g0, g1, -⟩ := g
      cases h
      intro q
      refine XPage.frame (Frame.of_views q fun t l hv => ?_) (fun l w => ?_) (xi q)
      · simp only [upd_apply]; split <;> simp_all
      · obtain ⟨r, j, rfl, hr⟩ := w
        refine ⟨r, j, rfl, ?_⟩
        rcases hr with hbd | ⟨h', d', e, hof, v, hj⟩
        · exact Or.inl hbd
        · have ne : h' ≠ hh := by intro e'; subst e'; rw [g1] at e; cases e
          refine Or.inr ⟨h', d', by simp [ne, e], hof, ?_, hj⟩
          simp only [upd_apply]; split <;> simp_all
    · cases h
  | delFinish d hh =>
    simp only [hstep] at h
    split at h
    · rename_i d' hdel
      split at h
      · rename_i g; obtain ⟨rfl, gall⟩ := g
        cases h
        simp only [List.all_eq_true, List.mem_range, Bool.or_eq_true, Bool.not_eq_true',
          beq_eq_false_iff_ne, ne_eq, beq_iff_eq] at gall
        intro q
        refine XPage.frame (Frame.of_views q fun _ _ hv => hv) (fun l w => ?_) (xi q)
        obtain ⟨r, j, rfl, hr⟩ := w
        refine ⟨r, j, rfl, ?_⟩
        rcases hr with hbd | ⟨h', d'', e, hof, v, hj⟩
        · exact Or.inl hbd
        · by_cases eh : h' = hh
          · subst eh
            have hborn : s.born r = true := by
              cases hb : s.born r with
              | true => rfl
              | false => rw [(xi r).unborn hb] at hj; simp at hj
            have hdead : s.mode r = .dead := by
              by_cases rl : r < c.pages
              · rcases gall r rl with n | n
                · exact absurd hof n
                · exact n
              · exact (inv.page r).bound (Nat.le_of_not_lt rl)
            exact Or.inl ⟨hborn, hdead⟩
          · exact Or.inr ⟨h', d'', by simp [eh, e], hof, v, hj⟩
      · cases h
    all_goals cases h
  | delDestroy d p =>
    have hfr := fun q (hq : q ≠ p) => hstep_frame (q := q) h (by simp [HAct.page?, hq.symm])
    simp only [hstep] at h
    split at h
    · rename_i g; obtain ⟨hst, gh, gm⟩ := g
      have hW : ∀ l, XWit s l → XWit o.s l := by cases h; xwit_tac
      cases h
      intro q
      by_cases e : q = p
      · subst e
        apply XPage.nowrite (xi q) hW
        all_goals (try simp only [HState.withCore_toState])
        all_goals (try step_simp)
        all_goals (try intros)
        all_goals first | rfl | assumption | grind | ((repeat' split) <;> grind) | (simp_all; done)
      · exact XPage.frame (hfr q e) hW (xi q)
    · cases h
  | delClaim d p =>
    have hfr := fun q (hq : q ≠ p) => hstep_frame (q := q) h (by simp [HAct.page?, hq.symm])
    simp only [hstep] at h
    split at h
    · rename_i d' hst
      split at h
      · rename_i g; obtain ⟨rfl, gm, gh⟩ := g
        have hq := inv.page p
        have pi := inv.core.page p
        have xp := xi p
        have hhd := fun t => hq.holderDel d t hst gm
        have ownX := xp.ownX; have freeX := xp.freeX
        have hC : (ord .claim).acq = true := hs.acq rfl
        split at h
        · -- a page in a theap: the walk writes "abandoned" into its word
          rename_i t' hm
          have hW : ∀ l, XWit s l → XWit o.s l := by cases h; xwit_tac
          cases h
          intro q
          by_cases e : q = p
          · subst e
            have hd : s.mode q ≠ .dead := gm
            have hb := (pi.geom hd).1
            have lt := XPage.latest xp hb hd
            have md := xp.modeW hd
            rw [hm] at lt md
            apply XPage.ownerWrite (t := d)
              (w := { xat s.toState q ((s.xhist q).length - 1) with tid := none }) xp hW
            · constructor <;> simp only [HState.withCore_toState] <;> xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
            · -- the old owner has not seen this write; the destroying thread has
              intro _ u _
              refine Or.inr ⟨q, (s.xhist q).length, rfl, Or.inr ⟨s.heapOf q, d, by simpa using hst,
                rfl, ?_, ?_⟩⟩ <;> step_simp <;> simp
            · xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
          · exact XPage.frame (hfr q e) hW (xi q)
        · -- an abandoned page: the walk only sets the owned bit
          rename_i hm
          have hW : ∀ l, XWit s l → XWit o.s l := by cases h; xwit_tac
          cases h
          intro q
          by_cases e : q = p
          · subst e
            have hho : s.holder q = none ∨ s.holder q = some d := by
              cases e : s.holder q with
              | none => exact Or.inl rfl
              | some t =>
                rcases hhd t e with rfl | h
                · exact Or.inr rfl
                · exact absurd h (hm t)
            have fx := fun e => freeX gm e
            have ox := ownX d
            apply XPage.nowrite xp hW
            all_goals (try simp only [HState.withCore_toState])
            all_goals (try step_simp)
            all_goals (try intros)
            all_goals first | rfl | assumption | grind | ((repeat' split) <;> grind)
          · exact XPage.frame (hfr q e) hW (xi q)
      · cases h
    all_goals cases h

/-- A live page whose heap is not currently being destroyed carries no `XWit`
stale-id witness. -/
theorem not_xwit_of_live_not_destroying {s : HState} {p : PageId}
    (hl : s.mode p ≠ .dead) (hnd : ∀ d, s.heap (s.heapOf p) ≠ .destroying d) (j : Nat) :
    ¬XWit s (.xw p j) := by
  rintro ⟨r, j', heq, hr⟩
  cases heq
  rcases hr with ⟨_, hd⟩ | ⟨h, d, hdel, rfl, _, _⟩
  · exact hl hd
  · exact hnd d hdel

/-- Discharges `hstep_preserves`'s holder requirement for `freeLocal`: when
`allowed` enables `.freeLocal`, page `p` is live and its heap is not being
destroyed, so `XPage` implies `s.holder p = some t`. -/
theorem hfreeLocal_holder_of {s : HState} {o : HOut} (inv : HInv c s)
    (xi : ∀ p, XPage c s.toState (XWit s) p) {a : HAct} (h : hstep c ord s a = some o) :
    ∀ t p b k, a = .core (.freeLocal t p b k) → s.holder p = some t := by
  rintro t p b k rfl
  simp only [hstep] at h
  split at h
  · rename_i hal
    obtain ⟨o', ho', _⟩ := Option.map_eq_some_iff.1 h
    have hnd : ∀ d, s.heap (s.heapOf p) ≠ .destroying d := by
      intro d he
      simp [allowed, allowed.allowedHeap, Act.page, he] at hal
    have hl : s.mode p ≠ .dead :=
      step_live inv.core ho' (allowed_not_init hal)
    exact freeLocal_holder_of inv.core xi ho' (fun _ _ _ _ e j => by
      cases e; exact not_xwit_of_live_not_destroying hl hnd j) t p b k rfl
  · cases h

/-- In every reachable state with heaps, both `HInv` and the thread-id word
invariant hold, even though `freeLocal` checks only `xthread_id`. -/
theorem hreachable_inv_xpage (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s) :
    HInv c s ∧ ∀ p, XPage c s.toState (XWit s) p := by
  induction hr with
  | init => exact ⟨hinv_init c, fun p => xpage_init c _ p⟩
  | step hr h ih =>
    obtain ⟨inv, xi⟩ := ih
    exact ⟨(hstep_preserves hs inv (hfreeLocal_holder_of inv xi h) h).2,
      hxpage_step hs inv xi h⟩

theorem _root_.Rimalloc.Model.hreachable_inv (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) : HInv c s :=
  (hreachable_inv_xpage hs hr).1

/-- **No reachable step races**, including every step of `mi_heap_destroy`
(for arena and OS-backed pages) and `freeLocal` decided by a relaxed load of
`xthread_id` alone. -/
theorem _root_.Rimalloc.Model.hreachable_raceFree (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) {a : HAct} {o : HOut} (hst : hstep c ord s a = some o) :
    o.race = false := by
  obtain ⟨inv, xi⟩ := hreachable_inv_xpage hs hr
  exact (hstep_preserves hs inv (hfreeLocal_holder_of inv xi hst) hst).1

theorem _root_.Rimalloc.Model.destroy_claim_unowned (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) {p : PageId} {d : Tid}
    (hd : s.heap (s.heapOf p) = .destroying d)
    (hm : s.mode p = .abandoned ∨ s.mode p = .mapped) : s.holder p = none ∨ s.holder p = some d :=
  destroy_claim_unowned_of_inv (hreachable_inv hs hr) hd hm

theorem _root_.Rimalloc.Model.destroy_progress (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) {h : HeapId} {d : Tid} (hd : s.heap h = .destroying d) :
    ∃ a, WalkStep d h a ∧ (hstep c ord s a).isSome :=
  destroy_progress_of_inv (hreachable_inv hs hr) hd

theorem hlinearizes (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {a : HAct} {o : HOut} (h : hstep c ord s a = some o) : HLinearizes c s a o.s :=
  hlinearizes_of_inv (hreachable_inv hs hr) h

theorem hreachable_xpage (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    (p : PageId) : XPage c s.toState (XWit s) p :=
  (hreachable_inv_xpage hs hr).2 p

/-- **The local free path is safe for any page whose heap is not currently
being destroyed.** Even while another heap is being destroyed, local frees on
unrelated heaps (including the main heap) are safe — and after `delFinish` no
post-destroy synchronisation barrier is needed. -/
theorem hfree_local_owner (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {p : PageId} {b : Nat} {t : Tid} {k : Nat}
    (hnd : ∀ d, s.heap (s.heapOf p) ≠ .destroying d)
    (hu : s.user p b = some t) (hrd : XReadable s.toState t p k)
    (ht : (xat s.toState p k).tid = some t) : s.holder p = some t ∧ s.mode p = .theap t := by
  have inv := hreachable_inv hs hr
  have hl := ((inv.core.page p).userAlloc b t hu).2.1
  exact free_local_owner_of (hreachable_xpage hs hr p) (inv.core.page p)
    (not_xwit_of_live_not_destroying hl hnd) hl hrd ht

/-- The holder's reads, and resolving a freed pointer, are exact with heaps
too, destroy or not. -/
theorem hholder_reads_exact (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {p : PageId} {t : Tid} {k : Nat} (hh : s.holder p = some t)
    (hrd : XReadable s.toState t p k) :
    (xat s.toState p k).tid = (s.mode p).owner ∧
      (xat s.toState p k).mapped = (s.mode p).isMappedW :=
  holder_reads_exact_of (hreachable_xpage hs hr p) ((hreachable_inv hs hr).core.page p) hh hrd

theorem hholder_mapped_iff (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {p : PageId} {t : Tid} {k : Nat} (hh : s.holder p = some t) (hncl : s.mode p ≠ .claimed)
    (hrd : XReadable s.toState t p k) :
    (xat s.toState p k).mapped = true ↔ s.mode p = .mapped :=
  holder_mapped_iff_of (hreachable_xpage hs hr p) ((hreachable_inv hs hr).core.page p) hh hncl hrd

theorem hfree_resolves (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {p : PageId} {b : Nat} {u : Tid} {k : Nat} (hu : s.user p b = some u)
    (hp : s.pending p b = false) (hrd : XReadable s.toState u p k) :
    s.pmap ((userAt c s.toState p b).addr / c.sliceSize) = some p ∧
    unalign c s.toState p (userAt c s.toState p b).addr (xat s.toState p k).interior =
      (blockAt c s.toState p b).addr :=
  free_resolves_of (hreachable_inv hs hr).core (hreachable_xpage hs hr p) hu hp hrd

end Rimalloc.Proofs
