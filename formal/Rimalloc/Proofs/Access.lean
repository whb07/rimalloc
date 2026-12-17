import Rimalloc.Model.Access
import Rimalloc.Proofs.ThreadId

/-!
# The page field rules hold

The rules of `Model/Access.lean`, for every step the L2 model can take:

* `held_by_holder`: a step touching a page's held fields is taken by the
  page's holder (`init` makes its taker the holder of a never-used page).
* `hdr_kept`: no step but `init` and `release` writes a page header: none
  takes away a thread's view of it, which a plain write would do.
* `release_no_live_blocks`: a released page has no block in use, so no
  thread is left with a reason to reach it.
* `push_ends_use`: a remote free gives up the block it frees, the freeing
  thread's only reason to reach a page it does not hold.

With `reachable_raceFree` (no step races), they are what the Rust page kernel
relies on: held fields go only to capabilities that hold the page (and
successive holders are ordered by the owned bit), fixed fields are only read
once the page is published, and a reference that is not the holder's ends with
the free that made it.
-/

namespace Rimalloc.Model.Access

open Rimalloc.Model
open Rimalloc.Proofs (free_local_owner)

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

theorem held_by_holder (hs : Sufficient ord) (hr : Reachable c ord s) {a : Act}
    (h : step c ord s a = some o) (ht : touchesHeld a = true) :
    (∃ t p st n bs bo, a = .init t p st n bs bo) ∨ s.holder a.page = some (actor a) := by
  cases a with
  | init t p st n bs bo => exact Or.inl ⟨t, p, st, n, bs, bo, rfl⟩
  | freeLocal t p b k =>
    right
    simp only [step] at h
    split at h
    · rename_i g
      obtain ⟨gu, -, hrd, htid⟩ := g
      exact (free_local_owner hs hr gu hrd htid).1
    · cases h
  | collectPartly t p =>
    right
    simp only [step] at h
    split at h
    · split at h
      · rename_i g; exact g.1
      · cases h
    · cases h
  | alloc t p size align adj =>
    right
    simp only [step] at h
    split at h
    · split at h
      · rename_i g; exact g.1
      · cases h
    · cases h
  | extend t p n =>
    right
    simp only [step] at h
    split at h
    · rename_i g; exact g
    · cases h
  | moveLocal t p =>
    right
    simp only [step] at h
    split at h
    · rename_i g; exact g
    · cases h
  | release t p | collect t p | abandon t p | map t p | unmap t p | reclaim t p | unown t p =>
    right
    simp only [step] at h
    split at h
    · rename_i g; exact g.1
    · cases h
  | _ => simp [touchesHeld] at ht

theorem hdr_kept {a : Act} (h : step c ord s a = some o) (ha : writesFixed a = false)
    {u : Tid} {p : PageId} (hv : s.view u (.hdr p) = true) : o.s.view u (.hdr p) = true := by
  cases a <;> simp only [writesFixed] at ha <;> simp only [step] at h <;>
    (repeat' split at h) <;>
    first
      | (cases h; done)
      | (cases h
         simp [hv, blkLocs, upd_apply]
         try (repeat' split) <;> first | (simp_all; done) | grind)

theorem release_no_live_blocks (hs : Sufficient ord) (hr : Reachable c ord s) {t : Tid}
    {p : PageId} (h : step c ord s (.release t p) = some o) :
    (s.page p).allocated = [] ∧ ∀ b, s.user p b = none := by
  have inv := reachable_inv hs hr
  simp only [step] at h
  split at h
  · rename_i g
    obtain ⟨-, hm, hu⟩ := g
    have nd : s.mode p ≠ .dead := by rcases hm with hm | hm <;> simp [hm]
    have hused := ((inv.page p).live nd).1.used
    have hnil : (s.page p).allocated = [] := by
      rw [hu] at hused
      exact List.eq_nil_of_length_eq_zero (by omega)
    refine ⟨hnil, fun b => ?_⟩
    cases hub : s.user p b with
    | none => rfl
    | some v =>
      have hb := ((inv.page p).userAlloc b v hub).1
      rw [hnil] at hb
      cases hb
  · cases h

theorem push_ends_use {t : Tid} {p : PageId} {b : Nat}
    (h : step c ord s (.push t p b) = some o) : o.s.user p b = none := by
  simp only [step] at h
  repeat' split at h
  all_goals first
    | (cases h; done)
    | (cases h; simp)

end Rimalloc.Model.Access
