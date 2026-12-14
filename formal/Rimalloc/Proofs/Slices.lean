import Rimalloc.Model.Arena
import Rimalloc.Proofs.Protocol

/-!
# The arena's bit-by-bit claim implements the slice claims of the page model

The page model (`Model/Protocol.lean`) claims a page's run of slices in one
step at `init` and frees it in one step at `release`. The arena model
(`Model/Arena.lean`) does what mimalloc does: it clears the bits one by one,
rolls them back on failure, and sets them again one by one.

This file connects the two through an atomic slice allocator
(`AStep`): a whole run of free slices is claimed, or a held run is freed,
in one step.

* `arena_refines`: every step of the arena model is an atomic claim, an
  atomic free, or invisible, when a slice counts as held only once its whole
  claim has succeeded (`absOwn`).
* `init_claims`, `release_frees`: the page model's `init` and `release` are
  exactly an atomic claim and an atomic free of the page's run, with the
  page id as the claimer.

So the page model's slice ownership is what mimalloc's non-atomic claim
provides.
-/

namespace Rimalloc.Model

/-- An atomic slice allocator: which agent holds each slice. -/
abbrev Own (α : Type) := Nat → Option α

/-- One step of the atomic slice allocator: `a` claims the free run
`st .. st+n-1`, or frees exactly the run it holds. -/
inductive AStep {α : Type} : Own α → Own α → Prop
  | claim {own own' : Own α} (a : α) (st n : Nat) :
      (∀ j ∈ sliceRange st n, own j = none) →
      (∀ j, own' j = if j ∈ sliceRange st n then some a else own j) → AStep own own'
  | free {own own' : Own α} (a : α) (st n : Nat) :
      (∀ j, own j = some a ↔ j ∈ sliceRange st n) →
      (∀ j, own' j = if j ∈ sliceRange st n then none else own j) → AStep own own'

namespace Arena

/-- A slice counts as held when its agent has finished claiming it. -/
def absOwn (s : State) : Own Agent := fun j =>
  match s.owner j with
  | some a => match s.pc a with
    | .owns _ _ _ => some a
    | _ => none
  | none => none

theorem mem_sliceRange {st n j : Nat} : j ∈ sliceRange st n ↔ st ≤ j ∧ j < st + n := by
  simp only [sliceRange, List.mem_range']
  constructor
  · rintro ⟨i, hi, rfl⟩; omega
  · intro h; exact ⟨j - st, by omega, by omega⟩

/-- When agent `a` neither starts nor ends in `owns`, and `owner` changes only
between `none` and `some a`, abstract slice ownership is unchanged. -/
private theorem absOwn_stutter {s s' : State} (a : Agent)
    (h1 : ∀ st n pu, s.pc a ≠ .owns st n pu)
    (h2 : ∀ st n pu, s'.pc a ≠ .owns st n pu)
    (hpc : ∀ b, b ≠ a → s'.pc b = s.pc b)
    (hown : ∀ j, s'.owner j = s.owner j ∨
      ((s'.owner j = none ∨ s'.owner j = some a) ∧ (s.owner j = none ∨ s.owner j = some a))) :
    absOwn s' = absOwn s := by
  have eval (st : State) (hst : ∀ st' n pu, st.pc a ≠ .owns st' n pu) (j : Nat)
      (ho : st.owner j = none ∨ st.owner j = some a) : absOwn st j = none := by
    simp only [absOwn]
    rcases ho with h | h
    · simp [h]
    · cases hp : st.pc a with
      | owns st' n pu => exact absurd hp (hst st' n pu)
      | _ => simp [h, hp]
  funext j
  rcases hown j with heq | ⟨hn', hn⟩
  · simp only [absOwn, heq]
    cases ho : s.owner j with
    | none => rfl
    | some b =>
      by_cases eb : b = a
      · subst eb
        cases hpa : s.pc b with
        | owns st' n pu => exact absurd hpa (h1 st' n pu)
        | _ =>
          cases hpb : s'.pc b with
          | owns st' n pu => exact absurd hpb (h2 st' n pu)
          | _ => simp [hpa, hpb]
      · simp [hpc b eb]
  · rw [eval s' h2 j hn', eval s h1 j hn]

/-- **The bit-by-bit claim implements an atomic slice allocator.** -/
theorem arena_refines {s s' : State} {a : Act} (inv : Inv s) (h : step s a = some s') :
    absOwn s' = absOwn s ∨ AStep (absOwn s) (absOwn s') := by
  -- Who holds what, abstractly, only changes when an agent enters or leaves `owns`.
  cases a with
  | start a st n pu =>
    simp only [step] at h; split at h
    · rename_i g; cases h
      left; exact absOwn_stutter a (by simp [g.1]) (by simp) (fun b eb => by simp [eb])
        (fun _ => Or.inl rfl)
    · cases h
  | claimNext a =>
    simp only [step] at h; split at h
    · rename_i st n k pu hpc
      split at h
      · rename_i hfree; cases h
        have hno : s.owner (st + k) = none := (inv.free_iff _).1 hfree
        by_cases hlast : k + 1 = n
        · -- the claim completes: the whole run becomes held
          right
          refine AStep.claim a st n (fun j hj => ?_) (fun j => ?_)
          · simp only [absOwn]
            cases ho : s.owner j with
            | none => rfl
            | some b =>
              by_cases e : b = a
              · subst e; simp [hpc]
              · -- b holds j, but so would a (j is in a's claim) or j is the free slice
                rw [mem_sliceRange] at hj
                by_cases hjk : j < st + k
                · have := inv.covers_owner a j (by rw [hpc]; simp [Covers]; omega)
                  rw [ho] at this; cases this; exact absurd rfl e
                · have : j = st + k := by omega
                  subst this; rw [hno] at ho; cases ho
          · simp only [absOwn, upd_apply]
            by_cases hj : j ∈ sliceRange st n
            · simp only [hj, ↓reduceIte]
              rw [mem_sliceRange] at hj
              by_cases e : j = st + k
              · simp [e, hlast]
              · have := inv.covers_owner a j (by rw [hpc]; simp [Covers]; omega)
                simp [e, this, hlast]
            · simp only [hj, ↓reduceIte]
              rw [mem_sliceRange] at hj
              have e : j ≠ st + k := by omega
              simp only [e, ↓reduceIte]
              cases ho : s.owner j with
              | none => rfl
              | some b =>
                by_cases eb : b = a
                · subst eb
                  have := inv.owner_covers j b ho
                  rw [hpc] at this; simp [Covers] at this; omega
                · simp [eb]
        · left; exact absOwn_stutter a (by simp [hpc]) (by simp [hlast]) (fun b eb => by simp [eb])
            (fun j => by by_cases e : j = st + k; · exact Or.inr ⟨Or.inr (by simp [e]), Or.inl (e ▸ hno)⟩
                         · exact Or.inl (by simp [e]))
      · cases h
        left; exact absOwn_stutter a (by simp [hpc]) (by simp) (fun b eb => by simp [eb])
          (fun _ => Or.inl rfl)
    all_goals cases h
  | rollbackNext a =>
    simp only [step] at h; split at h
    · rename_i st k hpc; cases h
      have hown := inv.covers_owner a (st + k) (by rw [hpc]; simp [Covers])
      left; exact absOwn_stutter a (by simp [hpc]) (by simp) (fun b eb => by simp [eb])
        (fun j => by by_cases e : j = st + k; · exact Or.inr ⟨Or.inl (by simp [e]), Or.inr (e ▸ hown)⟩
                     · exact Or.inl (by simp [e]))
    · rename_i st hpc; cases h
      left; exact absOwn_stutter a (by simp [hpc]) (by simp) (fun b eb => by simp [eb])
        (fun _ => Or.inl rfl)
    · cases h
  | commit a i v =>
    simp only [step] at h; split at h
    · split at h
      · cases h; left; rfl
      · cases h
    · cases h
  | release a =>
    simp only [step] at h; split at h
    · rename_i st n pu hpc; cases h
      right
      refine AStep.free a st n (fun j => ?_) (fun j => ?_)
      · simp only [absOwn]
        constructor
        · intro hj
          cases ho : s.owner j with
          | none => simp [ho] at hj
          | some b =>
            simp only [ho] at hj
            split at hj
            · obtain rfl := Option.some.inj hj
              have := inv.owner_covers j _ ho
              rw [hpc] at this; simpa [Covers, mem_sliceRange] using this
            · cases hj
        · intro hj
          have := inv.covers_owner a j (by rw [hpc]; simpa [Covers, mem_sliceRange] using hj)
          simp [this, hpc]
      · simp only [absOwn, upd_apply]
        by_cases hj : j ∈ sliceRange st n
        · have := inv.covers_owner a j (by rw [hpc]; simpa [Covers, mem_sliceRange] using hj)
          simp [hj, this]
        · simp only [hj, ↓reduceIte]
          cases ho : s.owner j with
          | none => rfl
          | some b =>
            by_cases eb : b = a
            · subst eb
              have := inv.owner_covers j b ho
              rw [hpc] at this; simp [Covers, mem_sliceRange] at this hj; omega
            · simp [eb]
    · cases h
  | freeNext a =>
    simp only [step] at h; split at h
    · rename_i st n k hpc
      split at h
      · rename_i hk; cases h
        have hown := inv.covers_owner a (st + k) (by rw [hpc]; simp [Covers]; omega)
        left; exact absOwn_stutter a (by simp [hpc])
          (by by_cases hkn : k + 1 = n <;> simp [hkn]) (fun b eb => by simp [eb])
          (fun j => by by_cases e : j = st + k; · exact Or.inr ⟨Or.inl (by simp [e]), Or.inr (e ▸ hown)⟩
                       · exact Or.inl (by simp [e]))
      · cases h
    · cases h

end Arena

/-- **`init` claims its run atomically.** -/
theorem init_claims {c : Cfg} {ord : Orders} {s : State} {o : Out} {t : Tid} {p : PageId}
    {st n bs bo : Nat} (h : step c ord s (.init t p st n bs bo) = some o) :
    AStep s.sliceOwner o.s.sliceOwner := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨-, -, -, -, -, -, gfree⟩ := g; cases h
    simp only [List.all_eq_true, beq_iff_eq] at gfree
    exact AStep.claim p st n gfree (fun j => by step_simp)
  · cases h

/-- **`release` frees exactly the page's run, atomically.** -/
theorem release_frees {c : Cfg} {ord : Orders} {s : State} {o : Out} {t : Tid} {p : PageId}
    (inv : Inv c s) (h : step c ord s (.release t p) = some o) :
    AStep s.sliceOwner o.s.sliceOwner := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, -, -⟩ := g; cases h
    have nd := (live_of_holder (inv.page p) gh).1
    refine AStep.free p (s.area p).1 (s.area p).2 (fun j => ⟨fun hj => ?_, fun hj => ?_⟩)
      (fun j => by step_simp)
    · exact ((inv.slice j).owner p hj).2.1
    · exact (inv.slice j).cover p nd hj
  · cases h

end Rimalloc.Model
