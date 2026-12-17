import Rimalloc.Proofs.Access
import Rimalloc.Proofs.Heap

/-!
# Who touches a thread heap

A thread heap's own state (its page queues, direct cache, page count, retire
bounds and statistics) changes exactly when a page joins or leaves it, and
when its owner allocates or frees in its pages. The Rust code gives those
fields only to the owning thread's heap token, and to heap destroy during
its exclusive epoch. This proves that split is the model's:

* `theap_moves_by_owner`: a step that puts a page into thread `t`'s theap or
  takes one out is thread `t`'s own;
* `destroy_exclusive`: while heap `h` is destroyed by thread `d`, every step
  on a page of `h` is `d`'s and nothing allocates in `h`, so the walk may
  empty other threads' theaps of `h` (`detach_pages_for_teardown`) without
  racing their owners.
-/

namespace Rimalloc.Model.Access

open Rimalloc.Model
open Rimalloc.Proofs (free_local_owner)

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

theorem theap_moves_by_owner (hs : Sufficient ord) (hr : Reachable c ord s) {a : Act}
    (h : step c ord s a = some o) {p : PageId} {t : Tid}
    (hch : (s.mode p = .theap t) ≠ (o.s.mode p = .theap t)) : actor a = t := by
  have inv := reachable_inv hs hr
  by_cases hq : p = a.page
  · subst hq
    cases a with
    | init u q st n bs bo =>
      simp only [step] at h; split at h
      · rename_i g
        have hd := ((inv.page q).unborn g.2.1).1
        cases h; simp [Act.page, actor, hd] at hch ⊢; exact hch
      · cases h
    | release u q =>
      simp only [step] at h; split at h
      · rename_i g
        cases h; simp [Act.page, actor] at hch ⊢
        have hh : s.holder q = some t := (inv.page q).theapHolder t hch
        rw [g.1] at hh; exact Option.some.inj hh
      · cases h
    | abandon u q =>
      simp only [step] at h; split at h
      · rename_i g
        cases h; simp [Act.page, actor, g.2] at hch ⊢; exact hch
      · cases h
    | reclaim u q =>
      simp only [step] at h; split at h
      · rename_i g
        have hb : s.mode q ≠ .theap t := by rcases g.2 with e | e <;> simp [e]
        cases h; simp [Act.page, actor, hb] at hch ⊢; exact hch
      · cases h
    | _ =>
      exfalso; apply hch
      simp only [step] at h
      repeat' split at h
      all_goals first
        | (cases h; done)
        | (cases h; simp [Act.page]; done)
        | (cases h; simp_all [Act.page]; done)
        | (cases h; simp_all [Act.page]
           exact absurd ((inv.page _).theapHolder t hch) (by simp_all))
  · exact absurd (by rw [(step_frame h hq).mode]) hch

theorem destroy_exclusive {s : HState} {a : HAct} {o : HOut} (h : hstep c ord s a = some o)
    {hp : HeapId} {d : Tid} (hd : s.heap hp = .destroying d) :
    (∀ ca, a = .core ca → s.heapOf ca.page = hp → actor ca = d) ∧
    (∀ t p q os st n bs bo, a = .init t p q os st n bs bo → q ≠ hp) := by
  refine ⟨?_, ?_⟩
  · rintro ca rfl hq
    simp only [hstep] at h
    split at h
    · rename_i g
      simp only [allowed, allowed.allowedHeap, hq, hd] at g
      cases ca <;> simp_all [actor]
    · cases h
  · rintro t p q os st n bs bo rfl rfl
    simp only [hstep] at h
    split at h
    · rename_i g; rw [hd] at g; exact absurd g.1 (by simp)
    · cases h

end Rimalloc.Model.Access
