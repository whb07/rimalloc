import Rimalloc.Model.Arena
import Rimalloc.Proofs.Step

/-!
# L3: slice claims are exclusive, and only a slice's owner changes it

`step_inv`: every step keeps `Arena.Inv`, even though claims, rollbacks and
frees set or clear one bit at a time. From the invariant:

* `owns_disjoint`: two agents never hold overlapping ranges;
* `owner_stable`: a slice an agent has cleared stays its own until it sets
  the bit again itself, whatever other agents do;
* `committed_stable`: only a slice's owner commits or decommits it, so a
  purge never decommits memory in use, and memory committed for a page
  stays committed while the page holds it.
-/

namespace Rimalloc.Model.Arena

theorem inv_init (cm : Nat → Bool) : Inv (State.init cm) := by
  refine ⟨fun i => ?_, fun i a h => ?_, fun a i h => ?_, fun a _ _ _ _ h => ?_, fun a _ _ _ h => ?_,
    fun a _ _ _ h => ?_⟩ <;> simp_all [State.init, Covers]

macro "arena_tac" : tactic => `(tactic| (
  constructor <;> intros <;> simp_all [upd_apply, Covers] <;> (repeat' split) <;>
    simp_all [Covers] <;> grind [Covers]))

theorem step_inv {s s' : State} {a : Act} (inv : Inv s) (h : step s a = some s') : Inv s' := by
  obtain ⟨hf, hoc, hco, hcl, hfl, hop⟩ := inv
  cases a with
  | start a st n pu =>
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨g1, g2⟩ := g; cases h
      constructor
      · simpa using hf
      · intro i b hb
        have := hoc i b hb
        by_cases e : b = a
        · subst e; rw [g1] at this; exact this.elim
        · simpa [upd_apply, e] using this
      · intro b i hb
        by_cases e : b = a
        · subst e; simp [Covers] at hb; omega
        · exact hco b i (by simpa [upd_apply, e] using hb)
      · intro b st' n' k pu' hb
        by_cases e : b = a
        · subst e; simp at hb; omega
        · exact hcl b st' n' k pu' (by simpa [upd_apply, e] using hb)
      · intro b st' n' k hb
        by_cases e : b = a
        · subst e; simp  at hb
        · exact hfl b st' n' k (by simpa [upd_apply, e] using hb)
      · intro b st' n' pu' hb
        by_cases e : b = a
        · subst e; simp  at hb
        · exact hop b st' n' pu' (by simpa [upd_apply, e] using hb)
    · cases h
  | claimNext a =>
    simp only [step] at h
    split at h
    · rename_i st n k pu hpc
      have hk := hcl a st n k pu hpc
      split at h
      · rename_i hfree; cases h
        have hno : s.owner (st + k) = none := (hf _).1 hfree
        refine ⟨fun i => ?_, fun i b hb => ?_, fun b i hb => ?_, fun b st' n' k' pu' hb => ?_,
          fun b st' n' k' hb => ?_, fun b st' n' pu' hb => ?_⟩
        · by_cases e : i = st + k <;> simp [e, hf]
        · by_cases e : i = st + k
          · subst e; simp  at hb; subst hb
            simp only [upd_apply, ↓reduceIte]; split <;> simp [Covers] <;> omega
          · simp only [upd_apply, e, ↓reduceIte] at hb
            have := hoc i b hb
            by_cases eb : b = a
            · subst eb; rw [hpc] at this; simp only [upd_apply, ↓reduceIte]
              simp only [Covers] at this; split <;> simp only [Covers] <;> omega
            · simpa [upd_apply, eb] using this
        · by_cases eb : b = a
          · subst eb
            simp only [upd_apply, ↓reduceIte] at hb
            by_cases e : i = st + k
            · simp [e]
            · have : Covers (s.pc b) i := by
                rw [hpc]; simp only [Covers]; split at hb <;> simp [Covers] at hb <;> omega
              simp [e, hco b i this]
          · have hb' : Covers (s.pc b) i := by simpa [upd_apply, eb] using hb
            have := hco b i hb'
            by_cases e : i = st + k
            · subst e; rw [hno] at this; cases this
            · simp [e, this]
        · by_cases eb : b = a
          · subst eb; simp only [upd_apply, ↓reduceIte] at hb
            split at hb <;> simp at hb <;> omega
          · exact hcl b st' n' k' pu' (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp only [upd_apply, ↓reduceIte] at hb; split at hb <;> simp at hb
          · exact hfl b st' n' k' (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp only [upd_apply, ↓reduceIte] at hb
            split at hb <;> simp at hb <;> omega
          · exact hop b st' n' pu' (by simpa [upd_apply, eb] using hb)
      · cases h
        refine ⟨hf, fun i b hb => ?_, fun b i hb => ?_, fun b st' n' k' pu' hb => ?_,
          fun b st' n' k' hb => ?_, fun b st' n' pu' hb => ?_⟩
        · have := hoc i b hb
          by_cases eb : b = a
          · subst eb; rw [hpc] at this; simpa [upd_apply, Covers] using this
          · simpa [upd_apply, eb] using this
        · by_cases eb : b = a
          · subst eb; apply hco b i; rw [hpc]; simpa [upd_apply, Covers] using hb
          · exact hco b i (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp  at hb
          · exact hcl b st' n' k' pu' (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp  at hb
          · exact hfl b st' n' k' (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp  at hb
          · exact hop b st' n' pu' (by simpa [upd_apply, eb] using hb)
    all_goals cases h
  | rollbackNext a =>
    simp only [step] at h
    split at h
    · rename_i st k hpc; cases h
      have hown : s.owner (st + k) = some a := hco a _ (by rw [hpc]; simp [Covers])
      refine ⟨fun i => ?_, fun i b hb => ?_, fun b i hb => ?_, fun b st' n' k' pu' hb => ?_,
        fun b st' n' k' hb => ?_, fun b st' n' pu' hb => ?_⟩
      · by_cases e : i = st + k <;> simp [e, hf]
      · by_cases e : i = st + k
        · simp [e] at hb
        · simp only [upd_apply, e, ↓reduceIte] at hb
          have := hoc i b hb
          by_cases eb : b = a
          · subst eb; rw [hpc] at this; simp [Covers] at this ⊢; omega
          · simpa [upd_apply, eb] using this
      · by_cases eb : b = a
        · subst eb; simp [Covers] at hb
          have := hco b i (by rw [hpc]; simp [Covers]; omega)
          simp [show i ≠ st + k by omega, this]
        · have := hco b i (by simpa [upd_apply, eb] using hb)
          by_cases e : i = st + k
          · subst e; rw [hown] at this; cases this; exact absurd rfl eb
          · simp [e, this]
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hcl b st' n' k' pu' (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hfl b st' n' k' (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hop b st' n' pu' (by simpa [upd_apply, eb] using hb)
    · rename_i st hpc; cases h
      refine ⟨hf, fun i b hb => ?_, fun b i hb => ?_, fun b st' n' k' pu' hb => ?_,
        fun b st' n' k' hb => ?_, fun b st' n' pu' hb => ?_⟩
      · have := hoc i b hb
        by_cases eb : b = a
        · subst eb; rw [hpc] at this; simp [Covers] at this; omega
        · simpa [upd_apply, eb] using this
      · by_cases eb : b = a
        · subst eb; simp [Covers] at hb
        · exact hco b i (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hcl b st' n' k' pu' (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hfl b st' n' k' (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hop b st' n' pu' (by simpa [upd_apply, eb] using hb)
    · cases h
  | commit a i v =>
    simp only [step] at h
    split at h
    · split at h
      · cases h; exact ⟨hf, hoc, hco, hcl, hfl, hop⟩
      · cases h
    · cases h
  | release a =>
    simp only [step] at h
    split at h
    · rename_i st n pu hpc; cases h
      have hn := hop a st n pu hpc
      refine ⟨hf, fun i b hb => ?_, fun b i hb => ?_, fun b st' n' k' pu' hb => ?_,
        fun b st' n' k' hb => ?_, fun b st' n' pu' hb => ?_⟩
      · have := hoc i b hb
        by_cases eb : b = a
        · subst eb; rw [hpc] at this; simpa [upd_apply, Covers] using this
        · simpa [upd_apply, eb] using this
      · by_cases eb : b = a
        · subst eb; apply hco b i; rw [hpc]; simpa [upd_apply, Covers] using hb
        · exact hco b i (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hcl b st' n' k' pu' (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb; omega
        · exact hfl b st' n' k' (by simpa [upd_apply, eb] using hb)
      · by_cases eb : b = a
        · subst eb; simp  at hb
        · exact hop b st' n' pu' (by simpa [upd_apply, eb] using hb)
    · cases h
  | freeNext a =>
    simp only [step] at h
    split at h
    · rename_i st n k hpc
      split at h
      · rename_i hk; cases h
        have hown : s.owner (st + k) = some a := hco a _ (by rw [hpc]; simp [Covers]; omega)
        refine ⟨fun i => ?_, fun i b hb => ?_, fun b i hb => ?_, fun b st' n' k' pu' hb => ?_,
          fun b st' n' k' hb => ?_, fun b st' n' pu' hb => ?_⟩
        · by_cases e : i = st + k <;> simp [e, hf]
        · by_cases e : i = st + k
          · simp [e] at hb
          · simp only [upd_apply, e, ↓reduceIte] at hb
            have := hoc i b hb
            by_cases eb : b = a
            · subst eb; rw [hpc] at this; simp only [upd_apply, ↓reduceIte]
              simp only [Covers] at this; split <;> simp [Covers] <;> omega
            · simpa [upd_apply, eb] using this
        · by_cases eb : b = a
          · subst eb
            simp only [upd_apply, ↓reduceIte] at hb
            split at hb
            · simp [Covers] at hb
            · simp [Covers] at hb
              have := hco b i (by rw [hpc]; simp [Covers]; omega)
              simp [show i ≠ st + k by omega, this]
          · have := hco b i (by simpa [upd_apply, eb] using hb)
            by_cases e : i = st + k
            · subst e; rw [hown] at this; cases this; exact absurd rfl eb
            · simp [e, this]
        · by_cases eb : b = a
          · subst eb; simp only [upd_apply, ↓reduceIte] at hb; split at hb <;> simp at hb
          · exact hcl b st' n' k' pu' (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp only [upd_apply, ↓reduceIte] at hb
            split at hb <;> simp at hb <;> omega
          · exact hfl b st' n' k' (by simpa [upd_apply, eb] using hb)
        · by_cases eb : b = a
          · subst eb; simp only [upd_apply, ↓reduceIte] at hb; split at hb <;> simp at hb
          · exact hop b st' n' pu' (by simpa [upd_apply, eb] using hb)
      · cases h
    · cases h

/-- The states an arena can reach. -/
inductive Reachable (cm : Nat → Bool) : State → Prop
  | init : Reachable cm (State.init cm)
  | step {s s' : State} {a : Act} : Reachable cm s → step s a = some s' → Reachable cm s'

theorem reachable_inv {cm : Nat → Bool} {s : State} (h : Reachable cm s) : Inv s := by
  induction h with
  | init => exact inv_init cm
  | step _ hs ih => exact step_inv ih hs

/-- **Two agents never hold overlapping ranges.** -/
theorem owns_disjoint {s : State} (inv : Inv s) {a b : Agent} (ne : a ≠ b)
    {st n st' n' : Nat} {pu pu' : Purpose}
    (ha : s.pc a = .owns st n pu) (hb : s.pc b = .owns st' n' pu') {i : Nat}
    (hi : st ≤ i ∧ i < st + n) (hi' : st' ≤ i ∧ i < st' + n') : False := by
  have e1 := inv.covers_owner a i (by rw [ha]; exact hi)
  have e2 := inv.covers_owner b i (by rw [hb]; exact hi')
  rw [e1] at e2; cases e2; exact ne rfl

/-- **A slice stays with its owner** until the owner itself gives it back:
no other agent's step can take it. -/
theorem owner_stable {s s' : State} (inv : Inv s) {a : Act} (h : step s a = some s')
    {i : Nat} {b : Agent} (hi : s.owner i = some b) (ne : a.agent ≠ b) :
    s'.owner i = some b := by
  have hcov := inv.owner_covers i b hi
  cases a with
  | start a' _ _ _ =>
    simp only [step] at h; split at h
    · cases h; exact hi
    · cases h
  | claimNext a' =>
    simp only [step] at h; split at h
    · rename_i st n k pu hpc
      split at h
      · rename_i hfree; cases h
        have : i ≠ st + k := by
          intro e; subst e; rw [(inv.free_iff _).1 hfree] at hi; cases hi
        simp [this, hi]
      · cases h; exact hi
    all_goals cases h
  | rollbackNext a' =>
    simp only [step] at h; split at h
    · rename_i st k hpc; cases h
      have ho : s.owner (st + k) = some a' := inv.covers_owner a' _ (by rw [hpc]; simp [Covers])
      have : i ≠ st + k := by intro e; subst e; rw [ho] at hi; cases hi; exact ne rfl
      simp [this, hi]
    · cases h; exact hi
    · cases h
  | commit a' _ _ =>
    simp only [step] at h; split at h
    · split at h
      · cases h; exact hi
      · cases h
    · cases h
  | release a' =>
    simp only [step] at h; split at h
    · cases h; exact hi
    · cases h
  | freeNext a' =>
    simp only [step] at h; split at h
    · rename_i st n k hpc
      split at h
      · rename_i hk; cases h
        have ho : s.owner (st + k) = some a' :=
          inv.covers_owner a' _ (by rw [hpc]; simp [Covers]; omega)
        have : i ≠ st + k := by intro e; subst e; rw [ho] at hi; cases hi; exact ne rfl
        simp [this, hi]
      · cases h
    · cases h

/-- **Only a slice's owner commits or decommits it.** Any step that changes
slice `i`'s commit bit is taken by the agent that has cleared `i`'s free bit.
`commit` checks only the range `st .. st + n - 1` recorded in the agent's local
state; the slice invariant guarantees that agent still owns every slice in that
range. So a purge decommits only slices it has claimed, never a slice in use,
and a slice committed for a page stays committed while the page holds it. -/
theorem committed_only_owner {s s' : State} (inv : Inv s) {a : Act} (h : step s a = some s')
    {i : Nat} (hc : s'.committed i ≠ s.committed i) : s.owner i = some a.agent := by
  cases a with
  | commit a' j v =>
    simp only [step] at h; split at h
    · rename_i st n pu hpc
      split at h
      · rename_i hrange; cases h
        by_cases e : i = j
        · subst e; exact inv.covers_owner a' i (by rw [hpc]; exact hrange)
        · simp [e] at hc
      · cases h
    · cases h
  | start | claimNext | rollbackNext | release | freeNext =>
    simp only [step] at h
    repeat' split at h
    all_goals (cases h; try exact absurd rfl hc)

/-- A slice someone else holds keeps its commit bit. -/
theorem committed_stable {s s' : State} (inv : Inv s) {a : Act} (h : step s a = some s')
    {i : Nat} {b : Agent} (hi : s.owner i = some b) (ne : a.agent ≠ b) :
    s'.committed i = s.committed i := by
  apply Classical.byContradiction
  intro hc
  rw [committed_only_owner inv h hc] at hi
  cases hi
  exact ne rfl

end Rimalloc.Model.Arena
