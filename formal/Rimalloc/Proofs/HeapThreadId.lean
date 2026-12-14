import Rimalloc.Proofs.Heap
import Rimalloc.Proofs.ThreadId

/-!
# The thread-id word with heap delete and destroy

The walk of `mi_heap_delete` takes pages out of other threads' theaps and
writes "abandoned" into their thread-id words. Those threads have not seen
that write: until the delete returns, a thread whose page was taken may
still read its own id and take the local free path on a page it no longer
holds. The heap precondition forbids frees into the heap during the delete,
and `delFinish` makes everything after the delete happen after it: from then
on, the local free decision is safe again (`hfree_local_owner`).

In the invariant, a stale owner write may be overwritten by a write that
only the deleting thread has seen (`XWit`).
-/

namespace Rimalloc.Proofs

open Rimalloc.Model

variable {c : Cfg} {ord : Orders}

/-- Writes to thread-id words of pages belonging to (or moved out of) a heap
currently being deleted, seen by its deleting thread. Scoped per page so that
unrelated heaps (including untouched main-heap pages) carry no stale-id
witnesses even while another heap is being deleted. -/
def XWit (s : HState) (l : Loc) : Prop :=
  ∃ h d k, s.heap h = .deleting d k ∧ s.view d l = true ∧
    ∃ p j, l = .xw p j ∧ j < (s.xhist p).length ∧
      (s.heapOf p = h ∨ s.movedFrom p = some h)

/-- A step of the page protocol keeps those witnesses. -/
theorem XWit.core {s : HState} {x : State}
    (hm : (∀ p, (s.xhist p).length ≤ (x.xhist p).length) ∧
      ∀ u p j, j < (s.xhist p).length → s.view u (.xw p j) = true → x.view u (.xw p j) = true)
    (heap : HeapId → HeapState) (he : heap = s.heap) (l : Loc) (w : XWit s l) :
    ∃ h d k, heap h = .deleting d k ∧ x.view d l = true ∧
      ∃ p j, l = .xw p j ∧ j < (x.xhist p).length ∧
        (s.heapOf p = h ∨ s.movedFrom p = some h) := by
  obtain ⟨h, d, k, e, v, p, j, rfl, hj, hp⟩ := w
  exact ⟨h, d, k, he ▸ e, hm.2 d p j hj v, p, j, rfl, Nat.lt_of_lt_of_le hj (hm.1 p), hp⟩

theorem frame_of_views {s : State} {v : Tid → View} (q : PageId)
    (hv : ∀ t l, s.view t l = true → v t l = true) : Frame s { s with view := v } q := by
  constructor <;> intros <;> simp_all

set_option hygiene false in
/-- A heap step keeps the deleting threads' witnesses. -/
macro "xwit_tac" : tactic => `(tactic| (
  rintro l ⟨h', d', k', e, v, r, j, rfl, hj, hown⟩
  refine ⟨h', d', k', e, ?_, r, j, rfl, ?_, hown⟩ <;>
    simp only [HState.withCore_toState, HState.withCore_heapOf, HState.withCore_movedFrom] <;>
    step_simp <;> (try simp_all) <;> grind))

set_option maxHeartbeats 4000000 in
/-- **Every step with heaps keeps the thread-id words' invariant.** -/
theorem hxpage_step (hs : Sufficient ord) {s : HState} {o : HOut} (inv : HInv c s)
    (xi : ∀ p, XPage c s.toState (XWit s) p) {a : HAct} (h : hstep c ord s a = some o) :
    ∀ p, XPage c o.s.toState (XWit o.s) p := by
  cases a with
  | core a =>
    simp only [hstep] at h
    split at h
    · obtain ⟨o', ho', rfl⟩ := Option.map_eq_some_iff.1 h
      intro p
      exact xpage_step hs inv.core xi (XWit.core (step_xmono ho') _ rfl) ho' p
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
      obtain ⟨h', d', k', e, v, r, j, rfl, hj, hown⟩ := w
      have ne : r ≠ p := by intro er; subst er; omega
      have hm := step_xmono ho'
      exact ⟨h', d', k', e, hm.2 d' r j hj v, r, j, rfl, Nat.lt_of_lt_of_le hj (hm.1 r),
        by simp [ne, hown]⟩
    · cases h
  | delStart d hh k =>
    simp only [hstep] at h
    split at h
    · rename_i g; obtain ⟨g0, g1, -⟩ := g
      cases h
      intro q
      refine XPage.frame (frame_of_views q fun t l hv => ?_) (fun l w => ?_) (xi q)
      · simp only [upd_apply]; split <;> simp_all
      · obtain ⟨h', d', k', e, v, p, j, rfl, hj, hown⟩ := w
        have ne : h' ≠ hh := by intro e'; subst e'; rw [g1] at e; cases e
        refine ⟨h', d', k', by simp [ne, e], ?_, p, j, rfl, hj, hown⟩
        simp only [upd_apply]; split <;> simp_all
    · cases h
  | delFinish d hh =>
    simp only [hstep] at h
    split at h
    · rename_i d' k hdel
      split at h
      · rename_i g; obtain ⟨rfl, -⟩ := g
        cases h
        intro q
        have x := xi q
        have fr : Frame s.toState { s with
            heap := upd s.heap hh .deleted
            view := fun u => (s.view u).join (s.view d) }.toState q := by
          constructor <;> intros <;> simp_all [View.join_apply]
        refine ⟨?_, ?_, ?_, ?_, ?_, ?_, fun k' t hk ht => ?_, ?_⟩
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).unborn
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).ownLt
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).run
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).modeW
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).ownX
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).freeX
        · obtain ⟨j, h1, h2, h3⟩ := x.stale k' t hk ht
          refine ⟨j, h1, h2, ?_⟩
          rcases h3 with h3 | ⟨h', d'', k'', e, v, w⟩
          · exact Or.inl (by simp [View.join_apply, h3])
          · by_cases eh : h' = hh
            · subst eh; rw [hdel] at e; cases e
              exact Or.inl (by simp [View.join_apply, v])
            · exact Or.inr ⟨h', d'', k'', by simp [eh, e],
                by simp [View.join_apply, v], w⟩
        · exact (XPage.frame fr (W' := fun _ => True) (fun _ _ => trivial) x).interior
      · cases h
    all_goals cases h
  | delMove d p =>
    simp only [hstep] at h
    split at h
    · rename_i g; obtain ⟨hst, gh, gm⟩ := g
      cases h
      have hne0 : s.heapOf p ≠ 0 := (inv.deleting _ _ _ hst).1
      intro q
      have hW : ∀ l, XWit s l → XWit { s.withCore ((⟨s.toState, false⟩ : Out).touch d (.fields p)).s with
          heapOf := upd s.heapOf p 0
          movedFrom := upd s.movedFrom p (some (s.heapOf p)) } l := by
        rintro l ⟨h', d', k', e, v, r, j, rfl, hj, hown⟩
        refine ⟨h', d', k', e, by step_simp; simp [v], r, j, rfl, by step_simp; exact hj, ?_⟩
        by_cases er : r = p
        · subst er
          rcases hown with rfl | hmf
          · exact Or.inr (by simp)
          · exact absurd ((inv.page r).movedMain h' hmf) hne0
        · simp [er, hown]
      by_cases e : q = p
      · subst e
        have xp := xi q
        apply XPage.nowrite xp hW <;> (try intros) <;> step_simp <;> simp_all [xp.ownX]
      · exact XPage.frame (by
          constructor <;> (intros; try (cases (‹Loc›))) <;> step_simp <;> (try simp_all) <;>
            grind) hW (xi q)
    · cases h
  | delDestroy d p =>
    simp only [hstep] at h
    split at h
    · rename_i g; obtain ⟨hst, gh, gm⟩ := g
      cases h
      intro q
      by_cases e : q = p
      · subst e
        apply XPage.nowrite (xi q) (by xwit_tac)
        all_goals (try simp only [HState.withCore_toState])
        all_goals (try step_simp)
        all_goals (try intros)
        all_goals first | (simp_all; done) | ((repeat' split) <;> simp_all; done) | grind
      · exact XPage.frame (by
          constructor <;> (intros; try (cases (‹Loc›))) <;>
            (try simp only [HState.withCore_toState]) <;> step_simp <;> (try simp_all) <;>
            grind) (by xwit_tac) (xi q)
    · cases h
  | delClaim d p =>
    simp only [hstep] at h
    split at h
    · rename_i d' k hst
      split at h
      · rename_i g; obtain ⟨rfl, gm, gos, gh⟩ := g
        have hq := inv.page p
        have pi := inv.core.page p
        have xp := xi p
        have hhd := fun t => hq.holderDel d k t hst gm
        have ownX := xp.ownX; have freeX := xp.freeX
        have hC : (ord .claim).acq = true := hs.acq rfl
        split at h
        · -- a page in a theap: the walk writes "abandoned" into its word
          rename_i t' hm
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
              (w := { xat s.toState q ((s.xhist q).length - 1) with tid := none }) xp (by xwit_tac)
            · constructor <;> simp only [HState.withCore_toState] <;> xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
            · -- the old owner has not seen this write; the deleting thread has
              intro _ u _
              refine Or.inr ⟨s.heapOf q, d, k, by simpa using hst, ?_, q, (s.xhist q).length, rfl,
                ?_, Or.inl (by simp)⟩ <;> step_simp <;> simp
            · xwrite_tac
            · simp only [HState.withCore_toState]; xwrite_tac
          · exact XPage.frame (by
              constructor <;> (intros; try (cases (‹Loc›))) <;>
                (try simp only [HState.withCore_toState]) <;> step_simp <;> (try simp_all) <;>
                grind) (by xwit_tac) (xi q)
        · -- an abandoned page: the walk only sets the owned bit
          rename_i hm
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
            apply XPage.nowrite xp (by xwit_tac)
            all_goals (try simp only [HState.withCore_toState])
            all_goals (try step_simp)
            all_goals (try intros)
            all_goals first | grind | ((repeat' split) <;> grind)
          · exact XPage.frame (by
              constructor <;> (intros; try (cases (‹Loc›))) <;>
                (try simp only [HState.withCore_toState]) <;> step_simp <;> (try simp_all) <;>
                grind) (by xwit_tac) (xi q)
      · cases h
    all_goals cases h

/-- A page that is neither in a deleting heap nor moved out of a still-deleting
heap carries no `XWit` stale-id witness. -/
theorem not_xwit_of_not_deleting {s : HState} {p : PageId}
    (hnd : ∀ d k, s.heap (s.heapOf p) ≠ .deleting d k)
    (hnm : movedDeleting s p = false) (j : Nat) : ¬XWit s (.xw p j) := by
  rintro ⟨h, d, k, hdel, _, r, j', heq, _, hown⟩
  cases heq
  rcases hown with rfl | hmf
  · exact hnd d k hdel
  · simp [movedDeleting, hmf, hdel] at hnm

/-- Discharges `hstep_preserves`'s holder requirement for `freeLocal`: when
`allowed` enables `.freeLocal`, page `p` is neither in a deleting heap nor
moved from a still-deleting one, so `XPage` implies `s.holder p = some t`. -/
theorem hfreeLocal_holder_of {s : HState} {o : HOut} (inv : HInv c s)
    (xi : ∀ p, XPage c s.toState (XWit s) p) {a : HAct} (h : hstep c ord s a = some o) :
    ∀ t p b k, a = .core (.freeLocal t p b k) → s.holder p = some t := by
  rintro t p b k rfl
  simp only [hstep] at h
  split at h
  · rename_i hal
    obtain ⟨o', ho', _⟩ := Option.map_eq_some_iff.1 h
    have hnd : ∀ d dk, s.heap (s.heapOf p) ≠ .deleting d dk := by
      intro d dk he
      simp [allowed, allowed.allowedHeap, Act.page, he] at hal
    have hnm : movedDeleting s p = false := by
      cases hm : movedDeleting s p with
      | false => rfl
      | true =>
        simp only [allowed, allowed.allowedHeap, Act.page] at hal
        cases he : s.heap (s.heapOf p) with
        | deleting d dk => exact absurd he (hnd d dk)
        | live => simp [hm] at hal
        | deleted => simp [hm] at hal
    exact freeLocal_holder_of inv.core xi ho' (fun _ _ _ _ e j => by
      cases e; exact not_xwit_of_not_deleting hnd hnm j) t p b k rfl
  · cases h

/-- In every reachable state with heaps, both `HInv` and the scoped thread-id
word invariant hold, even though `freeLocal` checks only `xthread_id`. -/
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

/-- **No reachable step races**, including every step of a heap delete or
destroy and `freeLocal` decided by a relaxed load of `xthread_id` alone. -/
theorem _root_.Rimalloc.Model.hreachable_raceFree (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) {a : HAct} {o : HOut} (hst : hstep c ord s a = some o) :
    o.race = false := by
  obtain ⟨inv, xi⟩ := hreachable_inv_xpage hs hr
  exact (hstep_preserves hs inv (hfreeLocal_holder_of inv xi hst) hst).1

theorem _root_.Rimalloc.Model.delete_claim_unowned (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) {p : PageId} {d : Tid} {k : Bool}
    (hd : s.heap (s.heapOf p) = .deleting d k)
    (hm : s.mode p = .abandoned ∨ s.mode p = .mapped) : s.holder p = none ∨ s.holder p = some d :=
  delete_claim_unowned_of_inv (hreachable_inv hs hr) hd hm

theorem _root_.Rimalloc.Model.delete_progress (hs : Sufficient ord) {s : HState}
    (hr : HReachable c ord s) {h : HeapId} {d : Tid} {k : Bool} (hd : s.heap h = .deleting d k) :
    ∃ a, WalkStep d h a ∧ (hstep c ord s a).isSome :=
  delete_progress_of_inv (hreachable_inv hs hr) hd

theorem hlinearizes (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {a : HAct} {o : HOut} (h : hstep c ord s a = some o) : HLinearizes c s a o.s :=
  hlinearizes_of_inv (hreachable_inv hs hr) h

theorem hreachable_xpage (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    (p : PageId) : XPage c s.toState (XWit s) p :=
  (hreachable_inv_xpage hs hr).2 p

/-- **The local free path is safe for any page not in (or moved out of) a
currently-deleting heap.** Even while another heap is being deleted, local
frees on unrelated heaps (including untouched main-heap pages) are safe. -/
theorem hfree_local_owner (hs : Sufficient ord) {s : HState} (hr : HReachable c ord s)
    {p : PageId} {b : Nat} {t : Tid} {k : Nat}
    (hnd : ∀ d dk, s.heap (s.heapOf p) ≠ .deleting d dk)
    (hnm : movedDeleting s p = false)
    (hu : s.user p b = some t) (hrd : XReadable s.toState t p k)
    (ht : (xat s.toState p k).tid = some t) : s.holder p = some t ∧ s.mode p = .theap t := by
  have inv := hreachable_inv hs hr
  exact free_local_owner_of (hreachable_xpage hs hr p) (inv.core.page p)
    (not_xwit_of_not_deleting hnd hnm) ((inv.core.page p).userAlloc b t hu).2.1 hrd ht

/-- The holder's reads, and resolving a freed pointer, are exact with heaps
too, delete or not. -/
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
