import Rimalloc.Model.Commit
import Rimalloc.Proofs.Slices

/-!
# L3b: commit state is sound, and the accounting balances

For every arena configuration and any number of slices and agents
(`reachable_inv`):

* only a slice's owner changes whether it is committed, and a purge only
  touches slices it has claimed (the phase facts of `Inv`);
* `committed_sound`: a slice marked committed is committed by the OS;
* `free_marked`: a free slice is committed by the OS exactly when it is
  marked, so no commit leaks and no decommit is lost;
* `use_accessible`: every slice a page may write is committed by the OS;
* `toPage_zero`: when setup reports a range as zero (`initially_zero`),
  every byte of it is zero, assuming the OS reports zeroed commits truthfully
  (the `rep` argument of the steps that commit);
* `changes_only_own`: a step changes whether a slice is committed only if
  its agent holds the slice, so a purge decommits only what it has claimed;
* `commit_refines_slices`: every step changes slice ownership by an atomic
  claim or free (`AStep`), which `Proofs/Slices.lean` shows the arena's
  bit-by-bit claim implements;
* `stat_balanced`: `stats.committed` counts exactly the committed slices
  (with overcommit, those in use), except in an overcommitting arena that
  was not zeroed, where the code charges committed slices again on every
  claim, as mimalloc does.
-/

namespace Rimalloc.Model.Commit

open Rimalloc.Model (upd upd_same upd_ne upd_apply)

/-- How many of slices `0 .. N-1` satisfy `f`. -/
def cnt (N : Nat) (f : Nat → Bool) : Nat := (List.range N).countP f

/-- Changing `f` at one slice below `N` changes the count by what changed there. -/
theorem cnt_change {N i : Nat} (hi : i < N) {f g : Nat → Bool} (h : ∀ j, j ≠ i → g j = f j) :
    (cnt N g : Int) = cnt N f + (if g i then 1 else 0) - (if f i then 1 else 0) := by
  induction N with
  | zero => omega
  | succ N ih =>
    simp only [cnt, List.range_succ, List.countP_append, List.countP_singleton] at ih ⊢
    by_cases e : i = N
    · subst e
      have hsame : (List.range i).countP g = (List.range i).countP f := by
        apply List.countP_congr
        intro j hj
        rw [h j (by simp at hj; omega)]
      rw [hsame]; split <;> split <;> simp_all <;> omega
    · have := ih (by omega)
      rw [h N (Ne.symm e)]
      push_cast
      rw [this]
      split <;> split <;> split <;> omega

/-- The slices an agent's phase holds. -/
def Covers : Pc → Nat → Prop
  | .setup st n _ _ _ _ _ _, i | .page st n _, i | .releasing st n _ _, i
  | .scheduling st n _, i | .purging st n _, i => st ≤ i ∧ i < st + n
  | .idle, _ | .drained _ _, _ => False

/-- The range of a phase lies within the arena. -/
def InArena (c : Cfg) : Pc → Prop
  | .setup st n _ _ _ _ _ _ | .page st n _ | .releasing st n _ _
  | .scheduling st n _ | .purging st n _ | .drained st n => 0 < n ∧ st + n ≤ c.slices
  | .idle => True

/-- What an agent's phase says about the slices it holds (and, for a purger
that drained a range, about that range). -/
def PhaseOk (c : Cfg) (s : State) : Pc → Prop
  | .idle => True
  | .drained st n => c.pinned = false ∧ ∀ i, st ≤ i → i < st + n → s.dirty i = true
  | .setup st n cmt partly kept iz fresh k =>
    k ≤ n ∧ (fresh → cmt) ∧ (partly → c.pinned = false ∧ cmt = false) ∧
    (!cmt && !partly → (∀ i, st ≤ i → i < st + n → s.committed i = true) ∨
                       (∀ i, st ≤ i → i < st + n → s.committed i = false)) ∧
    ∀ i, st ≤ i → i < st + n →
      s.acc i = s.committed i ∧
      (i < st + k → s.dirty i = true) ∧
      (iz → s.zero i = true) ∧
      (fresh → i < st + k → s.zero i = true) ∧
      (fresh → st + k ≤ i → s.committed i = false) ∧
      (cmt → i < st + k → s.committed i = true) ∧
      (partly && !kept → i < st + k → s.committed i = false)
  | .page st n none =>
    ∀ i, st ≤ i → i < st + n → s.committed i = true ∧ s.dirty i = true
  | .page st n (some b) =>
    b ≤ n ∧ ∀ i, st ≤ i → i < st + n → s.dirty i = true ∧
      (i < st + b → s.acc i = true ∧ s.committed i = false) ∧
      (st + b ≤ i → s.acc i = false ∧ s.committed i = false)
  | .releasing st n none k =>
    k < n ∧ ∀ i, st ≤ i → i < st + n → s.committed i = true ∧ s.dirty i = true
  | .releasing st n (some b) k =>
    k < n ∧ b ≤ n ∧ ∀ i, st ≤ i → i < st + n → s.dirty i = true ∧
      (i < st + b → s.acc i = true ∧ (s.committed i = true ↔ i < st + k)) ∧
      (st + b ≤ i → s.acc i = false ∧ s.committed i = false)
  | .scheduling st n k =>
    k ≤ n ∧ ∀ i, st ≤ i → i < st + n → s.dirty i = true ∧ s.acc i = s.committed i
  | .purging st n k =>
    c.pinned = false ∧ k ≤ n ∧ ∀ i, st ≤ i → i < st + n → s.dirty i = true ∧ s.acc i = s.committed i

/-- The accounting the code means to keep: with overcommit (and not pinned)
the committed slices in use, otherwise all committed slices. -/
def Balanced (c : Cfg) (s : State) : Prop :=
  (c.overcommit && !c.pinned && c.initZero → s.stat = cnt c.slices (fun i => s.acc i && s.dirty i)) ∧
  (!(c.overcommit && !c.pinned) → s.stat = cnt c.slices s.acc)

structure Inv (c : Cfg) (s : State) : Prop where
  owner_covers : ∀ i a, s.owner i = some a → Covers (s.pc a) i
  covers_owner : ∀ a i, Covers (s.pc a) i → s.owner i = some a
  in_arena : ∀ a, InArena c (s.pc a)
  phase : ∀ a, PhaseOk c s (s.pc a)
  committed_acc : ∀ i, s.committed i = true → s.acc i = true
  free_marked : ∀ i, s.owner i = none → s.acc i = s.committed i
  purge_dirty : ∀ i, s.purgeReq i = true → s.dirty i = true
  clean_zero : ∀ i, s.dirty i = false → s.zero i = true
  dirty_all : c.initZero = false → ∀ i, s.dirty i = true
  pinned_all : c.pinned → ∀ i, s.committed i = true
  pinned_nopurge : c.pinned → ∀ i, s.purgeReq i = false
  balanced : Balanced c s

theorem cnt_const (N : Nat) (b : Bool) : cnt N (fun _ => b) = if b then N else 0 := by
  induction N with
  | zero => simp [cnt]
  | succ N ih =>
    simp only [cnt, List.range_succ, List.countP_append, List.countP_singleton] at ih ⊢
    rw [ih]; cases b <;> simp

theorem allIn_iff {st n : Nat} {f : Nat → Bool} :
    allIn st n f = true ↔ ∀ i, st ≤ i → i < st + n → f i = true := by
  simp only [allIn, List.all_eq_true, List.mem_range']
  constructor
  · intro h i h1 h2; exact h i ⟨i - st, by omega, by omega⟩
  · rintro h _ ⟨k, hk, rfl⟩; exact h _ (by omega) (by omega)

theorem inRange_iff {st n i : Nat} : inRange st n i = true ↔ st ≤ i ∧ i < st + n := by
  simp [inRange]

theorem upd_self {α β : Type} [DecidableEq α] (f : α → β) (a : α) : upd f a (f a) = f := by
  funext x; by_cases e : x = a <;> simp [e]

theorem inv_init (c : Cfg) : Inv c (State.init c) := by
  have hc := cnt_const c.slices (c.eager || c.pinned)
  have hf := cnt_const c.slices false
  simp only [cnt] at hc hf
  refine ⟨fun i a h => ?_, fun a i h => ?_, fun a => ?_, fun a => ?_, fun i h => ?_, fun i _ => ?_,
    fun i h => ?_, fun i h => ?_, fun h i => ?_, fun hp i => ?_, fun hp i => ?_,
    ⟨fun h => ?_, fun h => ?_⟩⟩
    <;> simp_all [State.init, Covers, InArena, PhaseOk, cnt]
  · split <;> simp_all

/-! ## The three things a step does to a slice -/

@[simp] theorem touch_owner (c : Cfg) (s : State) (i : Nat) : (touch c s i).owner = s.owner := by
  unfold touch; split <;> split <;> rfl
@[simp] theorem touch_pc (c : Cfg) (s : State) (i : Nat) : (touch c s i).pc = s.pc := by
  unfold touch; split <;> split <;> rfl
@[simp] theorem touch_acc (c : Cfg) (s : State) (i : Nat) : (touch c s i).acc = s.acc := by
  unfold touch; split <;> split <;> rfl
@[simp] theorem touch_committed (c : Cfg) (s : State) (i : Nat) :
    (touch c s i).committed = s.committed := by
  unfold touch; split <;> split <;> rfl
@[simp] theorem touch_zero (c : Cfg) (s : State) (i : Nat) : (touch c s i).zero = s.zero := by
  unfold touch; split <;> split <;> rfl
@[simp] theorem touch_purgeReq (c : Cfg) (s : State) (i : Nat) :
    (touch c s i).purgeReq = s.purgeReq := by
  unfold touch; split <;> split <;> rfl
theorem touch_dirty (c : Cfg) (s : State) (i : Nat) :
    (touch c s i).dirty = if c.initZero then upd s.dirty i true else s.dirty := by
  unfold touch; split <;> split <;> rfl
theorem touch_stat (c : Cfg) (s : State) (i : Nat) :
    (touch c s i).stat = s.stat + if chargesFirstUse c s i then 1 else 0 := by
  unfold touch; split <;> split <;> simp_all

@[simp] theorem decommit_owner (s : State) (i : Nat) (k : Bool) : (decommit s i k).owner = s.owner := by
  unfold decommit; split <;> rfl
@[simp] theorem decommit_pc (s : State) (i : Nat) (k : Bool) : (decommit s i k).pc = s.pc := by
  unfold decommit; split <;> rfl
@[simp] theorem decommit_dirty (s : State) (i : Nat) (k : Bool) : (decommit s i k).dirty = s.dirty := by
  unfold decommit; split <;> rfl
@[simp] theorem decommit_zero (s : State) (i : Nat) (k : Bool) : (decommit s i k).zero = s.zero := by
  unfold decommit; split <;> rfl
@[simp] theorem decommit_purgeReq (s : State) (i : Nat) (k : Bool) :
    (decommit s i k).purgeReq = s.purgeReq := by
  unfold decommit; split <;> rfl

/-! ## Frame: an agent's phase facts only read the slices it holds -/

/-- Two states that agree on the slices a phase holds agree on its facts
(except a drained range, which it reads without holding). -/
theorem phase_frame {c : Cfg} {s s' : State} {p : Pc} (hp : ∀ st n, p ≠ .drained st n)
    (h : ∀ i, Covers p i → s'.acc i = s.acc i ∧ s'.committed i = s.committed i ∧
      s'.dirty i = s.dirty i ∧ s'.zero i = s.zero i) :
    PhaseOk c s p → PhaseOk c s' p := by
  cases p with
  | idle => intro _; trivial
  | drained st n => exact absurd rfl (hp st n)
  | setup st n cmt partly kept iz fresh k =>
    intro ⟨hk, hf, hpp, hu, hall⟩
    refine ⟨hk, hf, hpp, fun hc => ?_, fun i h1 h2 => ?_⟩
    · rcases hu hc with hu | hu
      · exact .inl fun i h1 h2 => by rw [(h i ⟨h1, h2⟩).2.1]; exact hu i h1 h2
      · exact .inr fun i h1 h2 => by rw [(h i ⟨h1, h2⟩).2.1]; exact hu i h1 h2
    · obtain ⟨ea, ec, ed, ez⟩ := h i ⟨h1, h2⟩
      rw [ea, ec, ed, ez]; exact hall i h1 h2
  | page st n sc =>
    cases sc with
    | none =>
      intro hall i h1 h2
      obtain ⟨_, ec, ed, _⟩ := h i ⟨h1, h2⟩
      rw [ec, ed]; exact hall i h1 h2
    | some b =>
      intro ⟨hb, hall⟩
      refine ⟨hb, fun i h1 h2 => ?_⟩
      obtain ⟨ea, ec, ed, _⟩ := h i ⟨h1, h2⟩
      rw [ea, ec, ed]; exact hall i h1 h2
  | releasing st n sc k =>
    cases sc with
    | none =>
      intro ⟨hk, hall⟩
      refine ⟨hk, fun i h1 h2 => ?_⟩
      obtain ⟨_, ec, ed, _⟩ := h i ⟨h1, h2⟩
      rw [ec, ed]; exact hall i h1 h2
    | some b =>
      intro ⟨hk, hb, hall⟩
      refine ⟨hk, hb, fun i h1 h2 => ?_⟩
      obtain ⟨ea, ec, ed, _⟩ := h i ⟨h1, h2⟩
      rw [ea, ec, ed]; exact hall i h1 h2
  | scheduling st n k =>
    intro ⟨hk, hall⟩
    refine ⟨hk, fun i h1 h2 => ?_⟩
    obtain ⟨ea, ec, ed, _⟩ := h i ⟨h1, h2⟩
    rw [ea, ec, ed]; exact hall i h1 h2
  | purging st n k =>
    intro ⟨hp, hk, hall⟩
    refine ⟨hp, hk, fun i h1 h2 => ?_⟩
    obtain ⟨ea, ec, ed, _⟩ := h i ⟨h1, h2⟩
    rw [ea, ec, ed]; exact hall i h1 h2

/-- Slices held by one agent are not held by another. -/
theorem Inv.covers_unique {c : Cfg} {s : State} (inv : Inv c s) {a b : Agent} {i : Nat}
    (ha : Covers (s.pc a) i) (hb : Covers (s.pc b) i) : a = b := by
  have := inv.covers_owner a i ha
  rw [inv.covers_owner b i hb] at this
  exact (Option.some.inj this).symm

/-- A drained range stays dirty while slices only become dirtier. -/
theorem drained_frame {c : Cfg} {s s' : State} {st n : Nat}
    (hd : ∀ j, s.dirty j = true → s'.dirty j = true) :
    PhaseOk c s (.drained st n) → PhaseOk c s' (.drained st n) :=
  fun ⟨hp, h⟩ => ⟨hp, fun i h1 h2 => hd i (h i h1 h2)⟩

/-- The accounting moves with one slice's change. -/
theorem balanced_change {c : Cfg} {s s' : State} {i : Nat} (hi : i < c.slices) (hb : Balanced c s)
    (hother : ∀ j, j ≠ i → s'.acc j = s.acc j ∧ s'.dirty j = s.dirty j) {δ : Int}
    (hstat : s'.stat = s.stat + δ)
    (h1 : c.overcommit && !c.pinned && c.initZero →
      δ = (if s'.acc i && s'.dirty i then 1 else 0) - (if s.acc i && s.dirty i then 1 else 0))
    (h2 : !(c.overcommit && !c.pinned) →
      δ = (if s'.acc i then 1 else 0) - (if s.acc i then 1 else 0)) : Balanced c s' := by
  obtain ⟨b1, b2⟩ := hb
  refine ⟨fun hc => ?_, fun hc => ?_⟩
  · rw [cnt_change hi (f := fun j => s.acc j && s.dirty j)
      (fun j e => by rw [(hother j e).1, (hother j e).2]), hstat, b1 hc, h1 hc]; omega
  · rw [cnt_change hi (f := s.acc) (fun j e => (hother j e).1), hstat, b2 hc, h2 hc]; omega

/-- A step by agent `a` that changes at most slice `i` (which it holds) and
its own phase, without changing which slices it holds, keeps `Inv` given the
facts about slice `i` and the new phase. -/
theorem Inv.local {c : Cfg} {s s' : State} (inv : Inv c s) {a : Agent} {i : Nat} {p' : Pc}
    (hcov : ∀ j, Covers p' j ↔ Covers (s.pc a) j) (hi : Covers (s.pc a) i)
    (howner : s'.owner = s.owner) (hpc : s'.pc = upd s.pc a p')
    (hpr : ∀ j, s'.purgeReq j = true → s.purgeReq j = true ∨ s'.dirty j = true)
    (hother : ∀ j, j ≠ i → s'.acc j = s.acc j ∧ s'.committed j = s.committed j ∧
      s'.dirty j = s.dirty j ∧ s'.zero j = s.zero j)
    (harena : InArena c p') (hphase : PhaseOk c s' p')
    (hca : s'.committed i = true → s'.acc i = true)
    (hdirty : s.dirty i = true → s'.dirty i = true)
    (hzero : s'.dirty i = false → s'.zero i = true)
    (hpin : c.pinned → s'.committed i = true)
    (hnp : c.pinned → ∀ j, s'.purgeReq j = false)
    (hbal : Balanced c s') : Inv c s' := by
  have own_i : s.owner i = some a := inv.covers_owner a i hi
  have hdm : ∀ j, s.dirty j = true → s'.dirty j = true := fun j hj => by
    by_cases e : j = i
    · subst e; exact hdirty hj
    · rw [(hother j e).2.2.1]; exact hj
  refine ⟨fun j b hb => ?_, fun b j hb => ?_, fun b => ?_, fun b => ?_, fun j hj => ?_,
    fun j hj => ?_, fun j hj => ?_, fun j hj => ?_, fun hz j => ?_, fun hp j => ?_, hnp, hbal⟩
  · rw [howner] at hb
    have := inv.owner_covers j b hb
    rw [hpc]; by_cases e : b = a
    · subst e; simp [hcov, this]
    · simpa [upd_apply, e] using this
  · rw [hpc] at hb; rw [howner]
    by_cases e : b = a
    · subst e; exact inv.covers_owner b j ((hcov j).1 (by simpa [upd_apply] using hb))
    · exact inv.covers_owner b j (by simpa [upd_apply, e] using hb)
  · rw [hpc]; by_cases e : b = a
    · subst e; simpa [upd_apply] using harena
    · simpa [upd_apply, e] using inv.in_arena b
  · rw [hpc]; by_cases e : b = a
    · subst e; simpa [upd_apply] using hphase
    · simp only [upd_apply, e, ↓reduceIte]
      cases hpb : s.pc b with
      | drained st n => exact drained_frame hdm (by simpa [hpb] using inv.phase b)
      | _ =>
        refine phase_frame (by simp) (fun j hj => hother j ?_) (by simpa [hpb] using inv.phase b)
        intro ej; subst ej; exact e (inv.covers_unique (by rw [hpb]; exact hj) hi)
  · by_cases e : j = i
    · subst e; exact hca hj
    · obtain ⟨ea, ec, _, _⟩ := hother j e
      rw [ea]; exact inv.committed_acc j (ec ▸ hj)
  · rw [howner] at hj
    have e : j ≠ i := by intro e; subst e; rw [own_i] at hj; cases hj
    obtain ⟨ea, ec, _, _⟩ := hother j e
    rw [ea, ec]; exact inv.free_marked j hj
  · rcases hpr j hj with h | h
    · exact hdm j (inv.purge_dirty j h)
    · exact h
  · by_cases e : j = i
    · subst e; exact hzero hj
    · obtain ⟨_, _, ed, ez⟩ := hother j e
      rw [ez]; exact inv.clean_zero j (ed ▸ hj)
  · exact hdm j (inv.dirty_all hz j)
  · by_cases e : j = i
    · subst e; exact hpin hp
    · obtain ⟨_, ec, _, _⟩ := hother j e
      rw [ec]; exact inv.pinned_all hp j

/-! ## Steps that keep the same slices -/

theorem inv_use {c : Cfg} {s s' : State} {a i : Nat} (inv : Inv c s)
    (h : step c s (.use a i) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n sc hpc
    by_cases hg : (inRange st n i && sc.all (fun b => decide (i < st + b))) = true
    · simp only [hg, ↓reduceIte, Option.some.injEq] at h
      subst h
      simp only [Bool.and_eq_true, inRange_iff] at hg
      obtain ⟨⟨h1, h2⟩, _⟩ := hg
      have hph := inv.phase a
      rw [hpc] at hph
      have hd : s.dirty i = true := by
        cases sc with
        | none => exact (hph i h1 h2).2
        | some b => exact (hph.2 i h1 h2).1
      refine inv.local (i := i) (p' := s.pc a) (fun j => Iff.rfl) (by rw [hpc]; exact ⟨h1, h2⟩)
        rfl (upd_self _ _).symm (fun j hj => .inl hj) (fun j e => by simp [e])
        (inv.in_arena a) ?_ (inv.committed_acc i) id (fun hd' => by simp_all)
        (fun hp => inv.pinned_all hp i) (fun hp => inv.pinned_nopurge hp) inv.balanced
      rw [hpc]; cases sc <;> exact hph
    · simp only [hg] at h; cases h
  · cases h

theorem inv_release {c : Cfg} {s s' : State} {a : Nat} (inv : Inv c s)
    (h : step c s (.release a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n sc hpc
    cases h
    have hph := inv.phase a
    have har := inv.in_arena a
    rw [hpc] at hph har
    obtain ⟨hn, hle⟩ := har
    refine inv.local (i := st) (p' := .releasing st n sc 0) (fun j => by rw [hpc]; rfl)
      (by rw [hpc]; exact ⟨Nat.le_refl _, by omega⟩) rfl rfl (fun j hj => .inl hj)
      (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) ⟨hn, hle⟩ ?_ (inv.committed_acc st) id (inv.clean_zero st)
      (fun hp => inv.pinned_all hp st) (fun hp => inv.pinned_nopurge hp) inv.balanced
    cases sc with
    | none => exact ⟨hn, hph⟩
    | some b =>
      obtain ⟨hb, hall⟩ := hph
      refine ⟨hn, hb, fun i h1 h2 => ?_⟩
      obtain ⟨hd, hlo, hhi⟩ := hall i h1 h2
      refine ⟨hd, fun hl => ⟨(hlo hl).1, ?_⟩, hhi⟩
      simp [(hlo hl).2]; omega
  · cases h

theorem inv_toPage {c : Cfg} {s s' : State} {a : Nat} (inv : Inv c s)
    (h : step c s (.toPage a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n cmt partly kept iz fresh k hpc
    have hph := inv.phase a
    have har := inv.in_arena a
    rw [hpc] at hph har
    obtain ⟨hn, hle⟩ := har
    obtain ⟨hk, hfc, _, hu, hall⟩ := hph
    by_cases hkn : k = n
    · subst hkn
      have common : ∀ p' : Pc, (∀ j, Covers p' j ↔ st ≤ j ∧ j < st + k) → InArena c p' →
          PhaseOk c s p' → Inv c { s with pc := upd s.pc a p' } := fun p' hc har' hph' =>
        inv.local (i := st) (p' := p') (fun j => by rw [hpc, hc]; rfl)
          (by rw [hpc]; exact ⟨Nat.le_refl _, by omega⟩) rfl rfl (fun j hj => .inl hj)
          (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) har' hph' (inv.committed_acc st) id
          (inv.clean_zero st) (fun hp => inv.pinned_all hp st) (fun hp => inv.pinned_nopurge hp) inv.balanced
      simp only [↓reduceIte] at h
      by_cases hall' : allIn st k s.committed = true
      · simp only [hall', ↓reduceIte, Option.some.injEq] at h
        subst h
        refine common _ (fun j => Iff.rfl) ⟨hn, hle⟩ (fun i h1 h2 => ⟨allIn_iff.1 hall' i h1 h2, ?_⟩)
        exact (hall i h1 h2).2.1 h2
      · simp only [hall', Bool.false_eq_true, ↓reduceIte] at h
        by_cases hg : (!cmt && !(partly && kept)) = true
        · simp only [hg, ↓reduceIte, Option.some.injEq] at h
          subst h
          simp only [Bool.and_eq_true, Bool.not_eq_true'] at hg
          obtain ⟨hcmt, hpk⟩ := hg
          have hnone : ∀ i, st ≤ i → i < st + k → s.committed i = false := by
            intro i h1 h2
            cases hp : partly
            · rcases hu (by simp [hcmt, hp]) with hu | hu
              · exact absurd (allIn_iff.2 hu) hall'
              · exact hu i h1 h2
            · have : kept = false := by simpa [hp] using hpk
              exact (hall i h1 h2).2.2.2.2.2.2 (by simp [hp, this]) h2
          refine common _ (fun j => Iff.rfl) ⟨hn, hle⟩ ⟨Nat.zero_le _, fun i h1 h2 => ?_⟩
          have hc := hnone i h1 h2
          refine ⟨(hall i h1 h2).2.1 h2, fun h => by omega, fun _ => ⟨?_, hc⟩⟩
          rw [(hall i h1 h2).1, hc]
        · simp only [hg, Bool.false_eq_true, ↓reduceIte] at h; cases h
    · simp only [hkn, ↓reduceIte] at h; cases h
  · cases h

theorem inv_extend {c : Cfg} {s s' : State} {a : Nat} {rep : Bool} (inv : Inv c s)
    (h : step c s (.extend a rep) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n b hpc
    by_cases hb : b < n
    · simp only [hb, ↓reduceIte, Option.some.injEq] at h
      subst h
      have hph := inv.phase a
      have har := inv.in_arena a
      rw [hpc] at hph har
      obtain ⟨hn, hle⟩ := har
      obtain ⟨_, hall⟩ := hph
      have hi := hall (st + b) (by omega) (by omega)
      obtain ⟨hd, _, hhi⟩ := hi
      obtain ⟨ha0, hc0⟩ := hhi (Nat.le_refl _)
      refine inv.local (i := st + b) (p' := .page st n (some (b + 1)))
        (fun j => by rw [hpc]; rfl) (by rw [hpc]; exact ⟨by omega, by omega⟩) rfl rfl
        (fun j hj => .inl hj) (fun j e => by simp [commitSlice, e]) ⟨hn, hle⟩ ?_
        (fun hc => by simp_all) id (fun hd' => by simp_all [commitSlice])
        (fun hp => by have := inv.pinned_all hp (st + b); simp_all) (fun hp => inv.pinned_nopurge hp) ?_
      · refine ⟨by omega, fun i h1 h2 => ?_⟩
        obtain ⟨hdi, hlo, hhi'⟩ := hall i h1 h2
        by_cases e : i = st + b
        · subst e; simp [commitSlice, hd, hc0]
        · simp only [commitSlice, upd_apply, e, ↓reduceIte]
          exact ⟨hdi, fun hl => hlo (by omega), fun hl => hhi' (by omega)⟩
      · refine balanced_change (i := st + b) (δ := 1) (by omega) inv.balanced
          (fun j e => by simp [commitSlice, e]) rfl (fun _ => ?_) (fun _ => ?_) <;>
          simp [commitSlice, ha0, hd]
    · simp only [hb, ↓reduceIte] at h; cases h
  · cases h

theorem inv_reconcileNext {c : Cfg} {s s' : State} {a : Nat} (inv : Inv c s)
    (h : step c s (.reconcileNext a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n sc k hpc
    by_cases hk : k < n
    · simp only [hk, ↓reduceIte, Option.some.injEq] at h
      subst h
      have hph := inv.phase a
      have har := inv.in_arena a
      rw [hpc] at hph har
      obtain ⟨hn, hle⟩ := har
      -- The slice reconciled now, and the new phase.
      let p' : Pc := if k + 1 = n then .scheduling st n 0 else .releasing st n sc (k + 1)
      have hcov : ∀ j, Covers p' j ↔ Covers (s.pc a) j := fun j => by
        rw [hpc]; simp only [p']; split <;> rfl
      have hinA : InArena c p' := by simp only [p']; split <;> exact ⟨hn, hle⟩
      cases sc with
      | none =>
        obtain ⟨_, hall⟩ := hph
        refine inv.local (i := st + k) (p' := p') hcov (by rw [hpc]; exact ⟨by omega, by omega⟩)
          rfl rfl (fun j hj => .inl hj) (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) hinA ?_
          (inv.committed_acc _) id (inv.clean_zero _) (fun hp => inv.pinned_all hp _) (fun hp => inv.pinned_nopurge hp) inv.balanced
        simp only [p']; split
        · exact ⟨Nat.zero_le _, fun i h1 h2 => ⟨(hall i h1 h2).2, by
            rw [inv.committed_acc i (hall i h1 h2).1, (hall i h1 h2).1]⟩⟩
        · exact ⟨by omega, hall⟩
      | some b =>
        obtain ⟨_, hb, hall⟩ := hph
        by_cases hkb : k < b
        · simp only [hkb, ↓reduceIte]
          refine inv.local (i := st + k) (p' := p') hcov (by rw [hpc]; exact ⟨by omega, by omega⟩)
            rfl rfl (fun j hj => .inl hj) (fun j e => by simp [e]) hinA ?_
            (fun _ => (hall _ (by omega) (by omega)).2.1 (by omega) |>.1) id
            (fun hd => by have := (hall (st + k) (by omega) (by omega)).1; simp_all)
            (fun hp => by simp) (fun hp => inv.pinned_nopurge hp) inv.balanced
          simp only [p']; split
          · refine ⟨Nat.zero_le _, fun i h1 h2 => ⟨(hall i h1 h2).1, ?_⟩⟩
            by_cases e : i = st + k
            · subst e; simp [(hall _ h1 h2).2.1 (by omega) |>.1]
            · simp only [upd_apply, e, ↓reduceIte]
              by_cases hib : i < st + b
              · have := (hall i h1 h2).2.1 hib
                rw [this.1]; simp [this.2]; omega
              · have := (hall i h1 h2).2.2 (by omega)
                rw [this.1, this.2]
          · refine ⟨by omega, hb, fun i h1 h2 => ⟨(hall i h1 h2).1, fun hib => ?_, fun hib => ?_⟩⟩
            · have := (hall i h1 h2).2.1 hib
              refine ⟨this.1, ?_⟩
              by_cases e : i = st + k
              · subst e; simp
              · simp only [upd_apply, e, ↓reduceIte, this.2]; omega
            · have := (hall i h1 h2).2.2 hib
              have e : i ≠ st + k := by omega
              simp only [upd_apply, e, ↓reduceIte]; exact this
        · simp only [hkb, ↓reduceIte]
          refine inv.local (i := st + k) (p' := p') hcov (by rw [hpc]; exact ⟨by omega, by omega⟩)
            rfl rfl (fun j hj => .inl hj) (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) hinA ?_
            (inv.committed_acc _) id (inv.clean_zero _) (fun hp => inv.pinned_all hp _) (fun hp => inv.pinned_nopurge hp) inv.balanced
          simp only [p']; split
          · refine ⟨Nat.zero_le _, fun i h1 h2 => ⟨(hall i h1 h2).1, ?_⟩⟩
            by_cases hib : i < st + b
            · have := (hall i h1 h2).2.1 hib
              rw [this.1]; simp [this.2]; omega
            · have := (hall i h1 h2).2.2 (by omega)
              rw [this.1, this.2]
          · refine ⟨by omega, hb, fun i h1 h2 => ⟨(hall i h1 h2).1, fun hib => ?_, (hall i h1 h2).2.2⟩⟩
            have := (hall i h1 h2).2.1 hib
            exact ⟨this.1, by rw [this.2]; omega⟩
    · simp only [hk, ↓reduceIte] at h; cases h
  · cases h

/-- What decommitting a held, dirty slice does, as `Inv.local` needs it. -/
theorem decommit_local {c : Cfg} {s : State} (inv : Inv c s) {i : Nat} {keep : Bool}
    (hi : i < c.slices) (hd : s.dirty i = true) :
    (∀ j, j ≠ i → (decommit s i keep).acc j = s.acc j ∧ (decommit s i keep).committed j = s.committed j ∧
      (decommit s i keep).dirty j = s.dirty j ∧ (decommit s i keep).zero j = s.zero j) ∧
    ((decommit s i keep).committed i = true → (decommit s i keep).acc i = true) ∧
    (s.committed i = true → Balanced c (decommit s i keep)) := by
  refine ⟨fun j e => ?_, fun hc => ?_, fun hc => ?_⟩
  · unfold decommit; split <;> simp [e]
  · by_cases hk : keep
    · simp only [decommit, hk, ↓reduceIte] at hc ⊢; exact inv.committed_acc i hc
    · simp [decommit, hk] at hc
  · have ha := inv.committed_acc i hc
    unfold decommit; split
    · exact inv.balanced
    · exact balanced_change (δ := -1) hi inv.balanced (fun j e => by simp [e])
        (by simp; omega) (fun _ => by simp [ha, hd]) (fun _ => by simp [ha])

theorem inv_scheduleNext {c : Cfg} {s s' : State} {a : Nat} {how : Sched} {keep : Bool}
    (inv : Inv c s) (h : step c s (.scheduleNext a how keep) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n k hpc
    split at h
    · rename_i hg
      simp only [Option.some.injEq] at h
      subst h
      obtain ⟨hk, hpk⟩ := hg
      have hph := inv.phase a
      have har := inv.in_arena a
      rw [hpc] at hph har
      obtain ⟨hn, hle⟩ := har
      obtain ⟨_, hall⟩ := hph
      have hi := hall (st + k) (by omega) (by omega)
      have hcov : ∀ j, Covers (.scheduling st n (k + 1)) j ↔ Covers (s.pc a) j := fun j => by
        rw [hpc]; rfl
      have hcv : Covers (s.pc a) (st + k) := by rw [hpc]; exact ⟨by omega, by omega⟩
      have phase_of : ∀ s1 : State, (∀ i, st ≤ i → i < st + n → s1.dirty i = true ∧ s1.acc i = s1.committed i) →
          PhaseOk c s1 (.scheduling st n (k + 1)) := fun _ h => ⟨by omega, h⟩
      cases how with
      | skip =>
        exact inv.local (i := st + k) hcov hcv rfl rfl (fun j hj => .inl hj)
          (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) ⟨hn, hle⟩ (phase_of s hall) (inv.committed_acc _) id
          (inv.clean_zero _) (fun hp => inv.pinned_all hp _) (fun hp => inv.pinned_nopurge hp) inv.balanced
      | later =>
        refine inv.local (i := st + k) hcov hcv rfl rfl (fun j hj => ?_)
          (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) ⟨hn, hle⟩ (phase_of _ hall) (inv.committed_acc _) id
          (inv.clean_zero _) (fun hp => inv.pinned_all hp _) (fun hp => by simp_all) inv.balanced
        by_cases e : j = st + k
        · subst e; exact .inr hi.1
        · exact .inl (by simpa [upd_apply, e] using hj)
      | now =>
        have hpin : c.pinned = false := by cases hp : c.pinned <;> simp_all
        by_cases hdc : (s.committed (st + k) && c.purgeDecommits) = true
        · simp only [hdc, ↓reduceIte]
          obtain ⟨hfr, hca, hbal⟩ := decommit_local (keep := keep) inv (i := st + k) (by omega) hi.1
          refine inv.local (i := st + k) hcov hcv (by simp) rfl (fun j hj => .inl (by simpa using hj))
            hfr ⟨hn, hle⟩ (phase_of _ fun i h1 h2 => ?_) hca (by simp) (fun hd => by simp_all)
            (fun hp => by simp_all) (fun hp => by simp_all) (hbal (by simp_all))
          by_cases e : i = st + k
          · subst e; unfold decommit; split
            · exact hall _ h1 h2
            · simp [hi.1]
          · obtain ⟨ea, ec, ed, _⟩ := hfr i e
            rw [ea, ec, ed]; exact hall i h1 h2
        · simp only [hdc, Bool.false_eq_true, ↓reduceIte]
          exact inv.local (i := st + k) hcov hcv rfl rfl (fun j hj => .inl hj)
            (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) ⟨hn, hle⟩ (phase_of s hall) (inv.committed_acc _) id
            (inv.clean_zero _) (fun hp => inv.pinned_all hp _) (fun hp => inv.pinned_nopurge hp) inv.balanced
    · cases h
  · cases h

theorem inv_purgeNext {c : Cfg} {s s' : State} {a : Nat} {keep : Bool}
    (inv : Inv c s) (h : step c s (.purgeNext a keep) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n k hpc
    by_cases hk : k < n
    · simp only [hk, ↓reduceIte, Option.some.injEq] at h
      subst h
      have hph := inv.phase a
      have har := inv.in_arena a
      rw [hpc] at hph har
      obtain ⟨hn, hle⟩ := har
      obtain ⟨hpin0, _, hall⟩ := hph
      have hi := hall (st + k) (by omega) (by omega)
      have hcov : ∀ j, Covers (.purging st n (k + 1)) j ↔ Covers (s.pc a) j := fun j => by
        rw [hpc]; rfl
      have hcv : Covers (s.pc a) (st + k) := by rw [hpc]; exact ⟨by omega, by omega⟩
      by_cases hdc : (s.committed (st + k) && c.purgeDecommits) = true
      · simp only [hdc, ↓reduceIte]
        obtain ⟨hfr, hca, hbal⟩ := decommit_local (keep := keep) inv (i := st + k) (by omega) hi.1
        refine inv.local (i := st + k) hcov hcv (by simp) rfl (fun j hj => .inl (by simpa using hj))
          hfr ⟨hn, hle⟩ ⟨hpin0, by omega, fun i h1 h2 => ?_⟩ hca (by simp) (fun hd => by simp_all)
          (fun hp => by simp_all) (fun hp => by simp_all) (hbal (by simp_all))
        by_cases e : i = st + k
        · subst e; unfold decommit; split
          · exact hall _ h1 h2
          · simp [hi.1]
        · obtain ⟨ea, ec, ed, _⟩ := hfr i e
          rw [ea, ec, ed]; exact hall i h1 h2
      · simp only [hdc, Bool.false_eq_true, ↓reduceIte]
        exact inv.local (i := st + k) hcov hcv rfl rfl (fun j hj => .inl hj)
          (fun _ _ => ⟨rfl, rfl, rfl, rfl⟩) ⟨hn, hle⟩ ⟨hpin0, by omega, hall⟩ (inv.committed_acc _) id
          (inv.clean_zero _) (fun hp => inv.pinned_all hp _) (fun hp => inv.pinned_nopurge hp) inv.balanced
    · simp only [hk, ↓reduceIte] at h; cases h
  · cases h

/-! ## Steps that take or give back a range -/

/-- Phase facts do not read who owns a slice or where other agents are. -/
theorem phase_owner_pc {c : Cfg} {s : State} {own : Nat → Option Agent} {pcs : Agent → Pc} {p : Pc} :
    PhaseOk c { s with owner := own, pc := pcs } p ↔ PhaseOk c s p := by
  cases p with
  | page _ _ sc => cases sc <;> rfl
  | releasing _ _ sc _ => cases sc <;> rfl
  | _ => rfl

/-- Nor which slices are marked for purge. -/
theorem phase_purge_pc {c : Cfg} {s : State} {pr : Nat → Bool} {pcs : Agent → Pc} {p : Pc} :
    PhaseOk c { s with purgeReq := pr, pc := pcs } p ↔ PhaseOk c s p := by
  cases p with
  | page _ _ sc => cases sc <;> rfl
  | releasing _ _ sc _ => cases sc <;> rfl
  | _ => rfl

/-- Agent `a`, holding nothing, claims the free range `st .. st+n-1` and moves
to phase `p'`, which holds exactly that range. -/
theorem Inv.claim_range {c : Cfg} {s : State} (inv : Inv c s) {a : Agent} {st n : Nat} {p' : Pc}
    (hnone : ∀ j, ¬Covers (s.pc a) j) (hfree : ∀ j, inRange st n j = true → s.owner j = none)
    (hcov : ∀ j, Covers p' j ↔ inRange st n j = true) (harena : InArena c p') (hphase : PhaseOk c s p') :
    Inv c { s with owner := fun j => if inRange st n j then some a else s.owner j,
                   pc := upd s.pc a p' } := by
  refine ⟨fun j b hb => ?_, fun b j hb => ?_, fun b => ?_, fun b => ?_, inv.committed_acc,
    fun j hj => ?_, inv.purge_dirty, inv.clean_zero, inv.dirty_all, inv.pinned_all,
    inv.pinned_nopurge, inv.balanced⟩
  · by_cases hr : inRange st n j = true
    · simp only [hr, ↓reduceIte, Option.some.injEq] at hb; subst hb
      simp [hcov, hr]
    · simp only [hr, Bool.false_eq_true, ↓reduceIte] at hb
      have hc := inv.owner_covers j b hb
      have e : b ≠ a := by intro e; subst e; exact hnone j hc
      simpa [upd_apply, e] using hc
  · by_cases e : b = a
    · subst e
      have hr : inRange st n j = true := (hcov j).1 (by simpa using hb)
      simp [hr]
    · have hc : Covers (s.pc b) j := by simpa [upd_apply, e] using hb
      have ho := inv.covers_owner b j hc
      have hr : inRange st n j = false := by
        cases hr : inRange st n j
        · rfl
        · rw [hfree j hr] at ho; cases ho
      simp [hr, ho]
  · by_cases e : b = a
    · subst e; simpa [upd_apply] using harena
    · simpa [upd_apply, e] using inv.in_arena b
  · rw [phase_owner_pc]
    by_cases e : b = a
    · subst e; simpa [upd_apply] using hphase
    · simpa [upd_apply, e] using inv.phase b
  · by_cases hr : inRange st n j = true
    · simp [hr] at hj
    · simp only [hr, Bool.false_eq_true, ↓reduceIte] at hj
      exact inv.free_marked j hj

/-- Agent `a` gives back the range `st .. st+n-1` it holds, whose slices are
marked exactly as committed, and moves to phase `p'`, which holds nothing. -/
theorem Inv.free_range {c : Cfg} {s : State} (inv : Inv c s) {a : Agent} {st n : Nat} {p' : Pc}
    (hcov : ∀ j, Covers (s.pc a) j ↔ inRange st n j = true)
    (hmarked : ∀ j, inRange st n j = true → s.acc j = s.committed j)
    (hnone : ∀ j, ¬Covers p' j) (harena : InArena c p') (hphase : PhaseOk c s p') :
    Inv c { s with owner := fun j => if inRange st n j then none else s.owner j,
                   pc := upd s.pc a p' } := by
  refine ⟨fun j b hb => ?_, fun b j hb => ?_, fun b => ?_, fun b => ?_, inv.committed_acc,
    fun j hj => ?_, inv.purge_dirty, inv.clean_zero, inv.dirty_all, inv.pinned_all,
    inv.pinned_nopurge, inv.balanced⟩
  · by_cases hr : inRange st n j = true
    · simp [hr] at hb
    · simp only [hr, Bool.false_eq_true, ↓reduceIte] at hb
      have hc := inv.owner_covers j b hb
      have e : b ≠ a := by intro e; subst e; exact hr ((hcov j).1 hc)
      simpa [upd_apply, e] using hc
  · by_cases e : b = a
    · subst e; exact absurd (by simpa [upd_apply] using hb) (hnone j)
    · have hc : Covers (s.pc b) j := by simpa [upd_apply, e] using hb
      have ho := inv.covers_owner b j hc
      have hr : inRange st n j = false := by
        cases hr : inRange st n j
        · rfl
        · exact absurd (inv.covers_unique ((hcov j).2 hr) hc) (Ne.symm e)
      simp [hr, ho]
  · by_cases e : b = a
    · subst e; simpa [upd_apply] using harena
    · simpa [upd_apply, e] using inv.in_arena b
  · rw [phase_owner_pc]
    by_cases e : b = a
    · subst e; simpa [upd_apply] using hphase
    · simpa [upd_apply, e] using inv.phase b
  · by_cases hr : inRange st n j = true
    · exact hmarked j hr
    · simp only [hr, Bool.false_eq_true, ↓reduceIte] at hj
      exact inv.free_marked j hj

theorem inv_claim {c : Cfg} {s s' : State} {a st n : Nat} {cmt : Bool} (inv : Inv c s)
    (h : step c s (.claim a st n cmt) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i hg
    simp only [Option.some.injEq] at h; subst h
    obtain ⟨hidle, hn, hle, hfree⟩ := hg
    have hfree' : ∀ j, inRange st n j = true → s.owner j = none := fun j hj => by
      have := allIn_iff.1 hfree j (inRange_iff.1 hj).1 (inRange_iff.1 hj).2
      simpa using this
    refine inv.claim_range (by rw [hidle]; simp [Covers]) hfree'
      (fun j => by simp [Covers, inRange_iff]) ⟨hn, hle⟩ ?_
    refine ⟨Nat.zero_le _, fun hf => by simp_all, fun hp => ?_, fun hc => ?_, fun i h1 h2 => ?_⟩
    · refine ⟨?_, by revert hp; cases cmt <;> simp⟩
      cases hpn : c.pinned
      · rfl
      · have : allIn st n s.committed = true :=
          allIn_iff.2 fun i _ _ => inv.pinned_all hpn i
        simp_all
    · by_cases hall : allIn st n s.committed = true
      · left; exact allIn_iff.1 hall
      · right; intro i h1 h2
        have hnone : allIn st n (fun i => !s.committed i) = true := by
          revert hc; cases cmt <;> simp_all
        simpa using allIn_iff.1 hnone i h1 h2
    · have hfr := hfree' i (inRange_iff.2 ⟨h1, h2⟩)
      refine ⟨inv.free_marked i hfr, fun h => by omega, fun hiz => ?_, fun _ h => by omega,
        fun hf _ => ?_, fun _ h => by omega, fun _ h => by omega⟩
      · simp only [Bool.and_eq_true] at hiz
        have := allIn_iff.1 hiz.2 i h1 h2
        exact inv.clean_zero i (by simpa using this)
      · simp only [Bool.and_eq_true] at hf
        simpa using allIn_iff.1 hf.2 i h1 h2
  · cases h

theorem inv_free {c : Cfg} {s s' : State} {a : Nat} (inv : Inv c s)
    (h : step c s (.free a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n k hpc
    split at h
    · rename_i hk
      simp only [Option.some.injEq] at h; subst h; subst hk
      have hph := inv.phase a
      rw [hpc] at hph
      exact inv.free_range (fun j => by rw [hpc]; simp [Covers, inRange_iff])
        (fun j hj => ((hph.2 j (inRange_iff.1 hj).1 (inRange_iff.1 hj).2).2))
        (fun j => by simp [Covers]) trivial trivial
    · cases h
  · cases h

theorem inv_purgeFree {c : Cfg} {s s' : State} {a : Nat} (inv : Inv c s)
    (h : step c s (.purgeFree a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n k hpc
    split at h
    · rename_i hk
      simp only [Option.some.injEq] at h; subst h; subst hk
      have hph := inv.phase a
      rw [hpc] at hph
      exact inv.free_range (fun j => by rw [hpc]; simp [Covers, inRange_iff])
        (fun j hj => ((hph.2.2 j (inRange_iff.1 hj).1 (inRange_iff.1 hj).2).2))
        (fun j => by simp [Covers]) trivial trivial
    · cases h
  · cases h

theorem inv_drain {c : Cfg} {s s' : State} {a st n : Nat} (inv : Inv c s)
    (h : step c s (.drain a st n) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i hg
    simp only [Option.some.injEq] at h; subst h
    obtain ⟨hidle, hn, hle, hreq⟩ := hg
    have hreq' := allIn_iff.1 hreq
    have hpin : c.pinned = false := by
      cases hp : c.pinned
      · rfl
      · have := inv.pinned_nopurge hp st; have := hreq' st (Nat.le_refl _) (by omega); simp_all
    refine ⟨fun j b hb => ?_, fun b j hb => ?_, fun b => ?_, fun b => ?_, inv.committed_acc,
      inv.free_marked, fun j hj => ?_, inv.clean_zero, inv.dirty_all, inv.pinned_all,
      fun hp j => by simp_all, inv.balanced⟩
    · have hc := inv.owner_covers j b hb
      have e : b ≠ a := by intro e; subst e; rw [hidle] at hc; exact hc
      simpa [upd_apply, e] using hc
    · by_cases e : b = a
      · subst e; simp [Covers] at hb
      · exact inv.covers_owner b j (by simpa [upd_apply, e] using hb)
    · by_cases e : b = a
      · subst e; simpa [upd_apply, InArena] using ⟨hn, hle⟩
      · simpa [upd_apply, e] using inv.in_arena b
    · by_cases e : b = a
      · subst e; rw [phase_purge_pc]; simp only [upd_apply, ↓reduceIte]
        exact ⟨hpin, fun i h1 h2 => inv.purge_dirty i (hreq' i h1 h2)⟩
      · rw [phase_purge_pc]; simpa [upd_apply, e] using inv.phase b
    · by_cases hr : inRange st n j = true
      · simp [hr] at hj
      · simp only [hr, Bool.false_eq_true, ↓reduceIte] at hj
        exact inv.purge_dirty j hj
  · cases h

theorem inv_purgeClaim {c : Cfg} {s s' : State} {a : Nat} {ok : Bool} (inv : Inv c s)
    (h : step c s (.purgeClaim a ok) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n hpc
    have hph := inv.phase a
    have har := inv.in_arena a
    rw [hpc] at hph har
    obtain ⟨hpin, hdirty⟩ := hph
    cases ok with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h; subst h
      -- Back to idle: nothing held before or after.
      have := inv.claim_range (st := st) (n := 0) (p' := .idle) (by rw [hpc]; simp [Covers])
        (fun j hj => by simp [inRange] at hj; omega) (fun j => by simp [Covers, inRange])
        trivial trivial
      have e : (fun j => if inRange st 0 j = true then some a else s.owner j) = s.owner := by
        funext j; simp only [inRange, Nat.add_zero]
        by_cases h1 : st ≤ j <;> by_cases h2 : j < st <;> simp [h1, h2] <;> omega
      simpa [e] using this
    | true =>
      simp only [↓reduceIte] at h
      split at h
      · rename_i hfree
        simp only [Option.some.injEq] at h; subst h
        have hfree' : ∀ j, inRange st n j = true → s.owner j = none := fun j hj => by
          simpa using allIn_iff.1 hfree j (inRange_iff.1 hj).1 (inRange_iff.1 hj).2
        exact inv.claim_range (by rw [hpc]; simp [Covers]) hfree'
          (fun j => by simp [Covers, inRange_iff]) har
          ⟨hpin, Nat.zero_le _, fun i h1 h2 =>
            ⟨hdirty i h1 h2, inv.free_marked i (hfree' i (inRange_iff.2 ⟨h1, h2⟩))⟩⟩
      · cases h
  · cases h

theorem inv_commitRest {c : Cfg} {s s' : State} {a i : Nat} {rep : Bool} (inv : Inv c s)
    (h : step c s (.commitRest a i rep) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n cmt partly kept iz fresh k hpc
    split at h
    · rename_i hg
      simp only [Option.some.injEq] at h; subst h
      obtain ⟨hkn, hpart, hkept, hin, hnc⟩ := hg
      subst hkn
      obtain ⟨h1, h2⟩ := inRange_iff.1 hin
      have hph := inv.phase a
      have har := inv.in_arena a
      rw [hpc] at hph har
      obtain ⟨hn, hle⟩ := har
      obtain ⟨hkk, hfc, hpp, hu, hall⟩ := hph
      obtain ⟨hpin, hcmt⟩ := hpp hpart
      have hi := hall i h1 h2
      have ha0 : s.acc i = false := by rw [hi.1, hnc]
      have hd0 : s.dirty i = true := hi.2.1 h2
      refine inv.local (i := i) (p' := s.pc a) (fun j => Iff.rfl) (by rw [hpc]; exact ⟨h1, h2⟩)
        rfl (upd_self _ _).symm (fun j hj => .inl hj)
        (fun j e => by simp [commitSlice, e]) (by rw [hpc]; exact ⟨hn, hle⟩) ?_
        (fun _ => by simp [commitSlice]) (fun _ => by simp [commitSlice, hd0])
        (fun hd => by simp_all [commitSlice]) (fun hp => by simp_all)
        (fun hp => inv.pinned_nopurge hp) ?_
      · rw [hpc]
        refine ⟨hkk, hfc, hpp, fun hc => by simp_all, fun j g1 g2 => ?_⟩
        obtain ⟨ea, ed, ez, ef, efc, ec, ep⟩ := hall j g1 g2
        by_cases e : j = i
        · subst e
          refine ⟨by simp [commitSlice], fun _ => by simp [commitSlice, hd0], fun hz => ?_,
            fun hf => by simp_all, fun hf => by simp_all, fun hc => by simp_all, fun hp => by simp_all⟩
          simp [commitSlice, ez hz]
        · simp only [commitSlice, upd_apply, e, ↓reduceIte]
          exact ⟨ea, ed, ez, ef, efc, ec, ep⟩
      · exact balanced_change (s' := commitSlice s i rep) (i := i) (δ := 1) (by omega) inv.balanced
          (fun j e => by simp [commitSlice, e]) rfl
          (fun _ => by simp [commitSlice, ha0, hd0]) (fun _ => by simp [commitSlice, ha0])
    · cases h
  · cases h

/-- Setting up one slice keeps `Inv`, given what the branch did to it. -/
theorem setup_step {c : Cfg} {s s2 : State} (inv : Inv c s) {a st n k : Nat}
    {cmt partly kept iz fresh kept' fresh' : Bool}
    (hpc : s.pc a = .setup st n cmt partly kept iz fresh k) (hk : k < n)
    (howner : s2.owner = s.owner) (hpr : s2.purgeReq = s.purgeReq)
    (hother : ∀ j, j ≠ st + k → s2.acc j = s.acc j ∧ s2.committed j = s.committed j ∧
      s2.dirty j = s.dirty j ∧ s2.zero j = s.zero j)
    (hd : s2.dirty (st + k) = true) (hac : s2.acc (st + k) = s2.committed (st + k))
    (hz : s.zero (st + k) = true → s2.zero (st + k) = true)
    (hfz : fresh' = true → s2.zero (st + k) = true)
    (hcm : cmt = true → s2.committed (st + k) = true)
    (hpk : (partly && !kept') = true → s2.committed (st + k) = false)
    (hun : (!cmt && !partly) = true → s2.committed (st + k) = s.committed (st + k))
    (hkk : kept = true → kept' = true) (hff : fresh' = true → fresh = true)
    (hpin : c.pinned → s2.committed (st + k) = true)
    (hbal : Balanced c s2) :
    Inv c { s2 with pc := upd s.pc a (.setup st n cmt partly kept' iz fresh' (k + 1)) } := by
  have hph := inv.phase a
  have har := inv.in_arena a
  rw [hpc] at hph har
  obtain ⟨hn, hle⟩ := har
  obtain ⟨_, hfc, hpp, hu, hall⟩ := hph
  refine inv.local (i := st + k) (p' := .setup st n cmt partly kept' iz fresh' (k + 1))
    (fun j => by rw [hpc]; rfl) (by rw [hpc]; exact ⟨by omega, by omega⟩) howner rfl
    (fun j hj => .inl (by rw [← hpr]; exact hj)) hother ⟨hn, hle⟩ ?_ (fun h => by rw [hac]; exact h)
    (fun _ => hd) (fun h => by rw [hd] at h; cases h) hpin
    (fun hp j => by rw [hpr]; exact inv.pinned_nopurge hp j) hbal
  refine ⟨by omega, fun hf => hfc (hff hf), hpp, fun hc => ?_, fun j h1 h2 => ?_⟩
  · rcases hu hc with hu | hu
    · left; intro j h1 h2
      by_cases e : j = st + k
      · subst e; rw [hun hc]; exact hu _ h1 h2
      · rw [(hother j e).2.1]; exact hu j h1 h2
    · right; intro j h1 h2
      by_cases e : j = st + k
      · subst e; rw [hun hc]; exact hu _ h1 h2
      · rw [(hother j e).2.1]; exact hu j h1 h2
  · obtain ⟨ea, ed, ez, ef, efc, ec, ep⟩ := hall j h1 h2
    by_cases e : j = st + k
    · subst e
      refine ⟨hac, fun _ => hd, fun hiz => hz (ez hiz), fun hf _ => hfz hf, fun _ h => by omega,
        fun hc _ => hcm hc, fun hp _ => hpk hp⟩
    · obtain ⟨ea', ec', ed', ez'⟩ := hother j e
      rw [ea', ec', ed', ez']
      refine ⟨ea, fun h => ed (by omega), ez, fun hf h => ef (hff hf) (by omega),
        fun hf h => efc (hff hf) (by omega), fun hc h => ec hc (by omega), fun hp h => ?_⟩
      apply ep _ (by omega)
      revert hp; cases kept <;> cases kept' <;> simp_all

theorem inv_setupNext {c : Cfg} {s s' : State} {a : Nat} {rep keep : Bool} (inv : Inv c s)
    (h : step c s (.setupNext a rep keep) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i st n cmt partly kept iz fresh k hpc
    by_cases hk : k < n
    · simp only [hk, ↓reduceIte, Option.some.injEq] at h
      subst h
      have hph := inv.phase a
      have har := inv.in_arena a
      rw [hpc] at hph har
      obtain ⟨hn, hle⟩ := har
      obtain ⟨_, hfc, hpp, _, hall⟩ := hph
      obtain ⟨ea, _, _, _, efc, _, _⟩ := hall (st + k) (by omega) (by omega)
      have hd1 : (touch c s (st + k)).dirty (st + k) = true := by
        rw [touch_dirty]; cases hz : c.initZero
        · simp only [Bool.false_eq_true, ↓reduceIte]; exact inv.dirty_all hz _
        · simp
      have hd1o : ∀ j, j ≠ st + k → (touch c s (st + k)).dirty j = s.dirty j := by
        intro j e; rw [touch_dirty]; split <;> simp [e]
      have hst1 := touch_stat c s (st + k)
      cases cmt with
      | true =>
        simp only [touch_committed, ↓reduceIte]
        by_cases hc0 : s.committed (st + k) = true
        · simp only [hc0, ↓reduceIte]
          refine setup_step (s2 := touch c s (st + k)) inv hpc hk (by simp) (by simp)
            (fun j e => by simp [hd1o j e]) hd1 (by simp [ea]) (fun h => by simp [h])
            (fun hf => absurd hc0 (by rw [efc hf (Nat.le_refl _)]; simp)) (fun _ => by simp [hc0])
            (fun hp => by have := (hpp (by revert hp; cases partly <;> simp)).2; simp at this)
            (fun h => by simp at h) id id (fun _ => by simp [hc0]) ?_
          refine balanced_change (i := st + k) (δ := if chargesFirstUse c s (st + k) then 1 else 0)
            (by omega) inv.balanced (fun j e => by simp [hd1o j e]) hst1 (fun hc => ?_) (fun hc => ?_)
          · simp only [Bool.and_eq_true, Bool.not_eq_true'] at hc
            obtain ⟨⟨ho, hpn⟩, hz⟩ := hc
            simp [chargesFirstUse, ho, hpn, hz, hc0, ea, hd1]
            cases s.dirty (st + k) <;> simp
          · simp only [Bool.not_eq_true', Bool.and_eq_false_iff] at hc
            have : chargesFirstUse c s (st + k) = false := by
              simp only [chargesFirstUse]; rcases hc with hc | hc <;> simp [hc]
            simp [this]
        · simp only [hc0, Bool.false_eq_true, ↓reduceIte]
          have ha0 : s.acc (st + k) = false := by rw [ea]; simpa using hc0
          refine setup_step (s2 := commitSlice (touch c s (st + k)) (st + k) rep) inv hpc hk
            (by simp [commitSlice]) (by simp [commitSlice])
            (fun j e => by simp [commitSlice, e, hd1o j e]) (by simp [commitSlice, hd1])
            (by simp [commitSlice]) (fun hz => by simp [commitSlice, hz])
            (fun hf => by simp only [Bool.and_eq_true] at hf; simp [commitSlice, hf.2])
            (fun _ => by simp [commitSlice])
            (fun hp => by have := (hpp (by revert hp; cases partly <;> simp)).2; simp at this)
            (fun h => by simp at h) id (fun hf => by simp only [Bool.and_eq_true] at hf; exact hf.1)
            (fun _ => by simp [commitSlice]) ?_
          have hch : chargesFirstUse c s (st + k) = false := by simp [chargesFirstUse, hc0]
          refine balanced_change (i := st + k) (δ := 1) (by omega) inv.balanced
            (fun j e => by simp [commitSlice, e, hd1o j e])
            (by simp [commitSlice, hst1, hch]) (fun _ => ?_) (fun _ => ?_)
          · simp [commitSlice, ha0, hd1]
          · simp [commitSlice, ha0]
      | false =>
        simp only [touch_committed, Bool.false_eq_true, ↓reduceIte]
        have hfr : fresh = false := by cases fresh <;> simp_all
        by_cases hp0 : (partly && s.committed (st + k)) = true
        · simp only [hp0, ↓reduceIte]
          simp only [Bool.and_eq_true] at hp0
          obtain ⟨hpt, hc0⟩ := hp0
          have hpin : c.pinned = false := (hpp hpt).1
          have ha0 : s.acc (st + k) = true := by rw [ea, hc0]
          cases keep with
          | true =>
            refine setup_step (s2 := decommit (touch c s (st + k)) (st + k) true) inv hpc hk
              (by simp) (by simp) (fun j e => by simp [decommit, hd1o j e]) (by simp [hd1])
              (by simp [decommit, ea]) (by simp [decommit]) (fun hf => by simp_all)
              (fun h => by simp at h) (fun h => by simp at h) (fun h => by simp_all)
              (fun hk => by simp [hk]) id (fun hp => by simp_all) ?_
            refine balanced_change (i := st + k) (δ := if chargesFirstUse c s (st + k) then 1 else 0)
              (by omega) inv.balanced (fun j e => by simp [decommit, hd1o j e]) (by simp [decommit, hst1])
              (fun hc => ?_) (fun hc => ?_)
            · simp only [Bool.and_eq_true, Bool.not_eq_true'] at hc
              obtain ⟨⟨ho, hpn⟩, hz⟩ := hc
              simp [decommit, chargesFirstUse, ho, hpn, hz, hc0, ha0, hd1]
              cases s.dirty (st + k) <;> simp
            · have : chargesFirstUse c s (st + k) = false := by
                simp only [chargesFirstUse]; revert hc; cases c.overcommit <;> cases c.pinned <;> simp
              simp [decommit, this]
          | false =>
            refine setup_step (s2 := decommit (touch c s (st + k)) (st + k) false) inv hpc hk
              (by simp) (by simp) (fun j e => by simp [decommit, e, hd1o j e])
              (by simp [hd1]) (by simp [decommit]) (by simp [decommit]) (fun hf => by simp_all)
              (fun h => by simp at h) (fun _ => by simp [decommit]) (fun h => by simp_all)
              (fun hk => by simp [hk]) id (fun hp => by simp_all) ?_
            refine balanced_change (i := st + k)
              (δ := (if chargesFirstUse c s (st + k) then 1 else 0) - 1)
              (by omega) inv.balanced (fun j e => by simp [decommit, e, hd1o j e])
              (by simp [decommit, hst1]; omega) (fun hc => ?_) (fun hc => ?_)
            · simp only [Bool.and_eq_true, Bool.not_eq_true'] at hc
              obtain ⟨⟨ho, hpn⟩, hz⟩ := hc
              simp [decommit, chargesFirstUse, ho, hpn, hz, hc0, ha0]
              cases s.dirty (st + k) <;> simp
            · have : chargesFirstUse c s (st + k) = false := by
                simp only [chargesFirstUse]; revert hc; cases c.overcommit <;> cases c.pinned <;> simp
              simp [decommit, this, ha0]
        · simp only [hp0, Bool.false_eq_true, ↓reduceIte]
          refine setup_step (s2 := touch c s (st + k)) inv hpc hk (by simp) (by simp)
            (fun j e => by simp [hd1o j e]) hd1 (by simp [ea]) (fun h => by simp [h]) (fun hf => by simp_all)
            (fun h => by simp at h)
            (fun hp => by
              simp only [Bool.and_eq_true, Bool.not_eq_true'] at hp
              simp only [touch_committed]; revert hp0; simp [hp.1])
            (fun _ => by simp) id id (fun hp => by simp [inv.pinned_all hp]) ?_
          refine balanced_change (i := st + k) (δ := if chargesFirstUse c s (st + k) then 1 else 0)
            (by omega) inv.balanced (fun j e => by simp [hd1o j e]) hst1 (fun hc => ?_) (fun hc => ?_)
          · simp only [Bool.and_eq_true, Bool.not_eq_true'] at hc
            obtain ⟨⟨ho, hpn⟩, hz⟩ := hc
            simp only [touch_acc, hd1, ea, chargesFirstUse, ho, hpn, hz]
            cases s.committed (st + k) <;> cases s.dirty (st + k) <;> simp
          · have : chargesFirstUse c s (st + k) = false := by
              simp only [chargesFirstUse]; revert hc; cases c.overcommit <;> cases c.pinned <;> simp
            simp [this]
    · simp only [hk, ↓reduceIte] at h; cases h
  · cases h

/-! ## The invariant, and what it gives -/

theorem step_inv {c : Cfg} {s s' : State} {a : Act} (inv : Inv c s) (h : step c s a = some s') :
    Inv c s' := by
  cases a with
  | claim => exact inv_claim inv h
  | setupNext => exact inv_setupNext inv h
  | commitRest => exact inv_commitRest inv h
  | toPage => exact inv_toPage inv h
  | extend => exact inv_extend inv h
  | use => exact inv_use inv h
  | release => exact inv_release inv h
  | reconcileNext => exact inv_reconcileNext inv h
  | scheduleNext => exact inv_scheduleNext inv h
  | free => exact inv_free inv h
  | drain => exact inv_drain inv h
  | purgeClaim => exact inv_purgeClaim inv h
  | purgeNext => exact inv_purgeNext inv h
  | purgeFree => exact inv_purgeFree inv h

/-- The states an arena can reach. -/
inductive Reachable (c : Cfg) : State → Prop
  | init : Reachable c (State.init c)
  | step {s s' : State} {a : Act} : Reachable c s → step c s a = some s' → Reachable c s'

theorem reachable_inv {c : Cfg} {s : State} (h : Reachable c s) : Inv c s := by
  induction h with
  | init => exact inv_init c
  | step _ hs ih => exact step_inv ih hs

/-- A slice marked committed is committed by the OS. -/
theorem committed_sound {c : Cfg} {s : State} (h : Reachable c s) (i : Nat) :
    s.committed i = true → s.acc i = true :=
  (reachable_inv h).committed_acc i

/-- A free slice is committed by the OS exactly when it is marked committed:
no commit leaks (97b9bb3b) and no decommit is lost (d952a0d6). -/
theorem free_marked {c : Cfg} {s : State} (h : Reachable c s) (i : Nat) :
    s.owner i = none → s.acc i = s.committed i :=
  (reachable_inv h).free_marked i

/-- Every slice a page may write is committed by the OS. -/
theorem use_accessible {c : Cfg} {s s' : State} {a i : Nat} (h : Reachable c s)
    (hs : step c s (.use a i) = some s') : s.acc i = true := by
  have inv := reachable_inv h
  simp only [step] at hs
  split at hs
  · rename_i st n sc hpc
    by_cases hg : (inRange st n i && sc.all (fun b => decide (i < st + b))) = true
    · simp only [Bool.and_eq_true, inRange_iff] at hg
      obtain ⟨⟨h1, h2⟩, hu⟩ := hg
      have hph := inv.phase a
      rw [hpc] at hph
      cases sc with
      | none => exact inv.committed_acc i (hph i h1 h2).1
      | some b => exact ((hph.2 i h1 h2).2.1 (by simpa using hu)).1
    · simp only [hg] at hs; cases hs
  · cases hs

/-- When setup is done and reports its range as zero (`initially_zero`, from
a never-dirty range or a fresh commit the OS reported zero), every byte of
the range is zero. -/
theorem toPage_zero {c : Cfg} {s : State} {a st n : Nat} {cmt partly kept iz fresh : Bool}
    (h : Reachable c s) (hpc : s.pc a = .setup st n cmt partly kept iz fresh n)
    (hz : (iz || fresh) = true) : ∀ i, st ≤ i → i < st + n → s.zero i = true := by
  have hph := (reachable_inv h).phase a
  rw [hpc] at hph
  intro i h1 h2
  obtain ⟨_, _, ez, ef, _⟩ := hph.2.2.2.2 i h1 h2
  cases hiz : iz
  · exact ef (by simpa [hiz] using hz) h2
  · exact ez hiz

/-- `stats.committed` counts exactly the committed slices (with overcommit,
those in use), wherever the code means it to balance. -/
theorem stat_balanced {c : Cfg} {s : State} (h : Reachable c s) : Balanced c s :=
  (reachable_inv h).balanced

/-- The agent taking a step. -/
def Act.agent : Act → Agent
  | .claim a _ _ _ | .setupNext a _ _ | .commitRest a _ _ | .toPage a | .extend a _ | .use a _
  | .release a | .reconcileNext a | .scheduleNext a _ _ | .free a | .drain a _ _
  | .purgeClaim a _ | .purgeNext a _ | .purgeFree a => a

/-- Only a slice's owner changes whether it is committed: a step changes the
committed bit or the OS commit of a slice only if its agent holds the slice,
before and after the step. In particular a purge decommits only slices it has
claimed, never a page's. -/
theorem changes_only_own {c : Cfg} {s s' : State} {a : Act} (h : Reachable c s)
    (hs : step c s a = some s') (i : Nat)
    (hchg : s'.acc i ≠ s.acc i ∨ s'.committed i ≠ s.committed i) :
    s.owner i = some a.agent := by
  have inv := reachable_inv h
  apply inv.covers_owner
  -- A step that changes them only at `j` changes them here only if `i = j`.
  have at_j : ∀ j, (∀ k, k ≠ j → s'.acc k = s.acc k ∧ s'.committed k = s.committed k) → i = j :=
    fun j hj => by
      cases Nat.decEq i j with
      | isTrue e => exact e
      | isFalse e => rw [(hj i e).1, (hj i e).2] at hchg; simp at hchg
  cases a with
  | claim ag st n cmt =>
    exfalso; simp only [step] at hs; split at hs
    · simp only [Option.some.injEq] at hs; subst hs; simp at hchg
    · cases hs
  | toPage ag =>
    exfalso; simp only [step] at hs; split at hs
    · rename_i st n cmt partly kept _ _ k hpc
      by_cases hk : k = n
      · simp only [hk, ↓reduceIte] at hs
        by_cases ha : allIn st n s.committed = true
        · simp only [ha, ↓reduceIte, Option.some.injEq] at hs; subst hs; simp at hchg
        · simp only [ha, Bool.false_eq_true, ↓reduceIte] at hs
          by_cases hg : (!cmt && !(partly && kept)) = true
          · simp only [hg, ↓reduceIte, Option.some.injEq] at hs; subst hs; simp at hchg
          · simp only [hg, Bool.false_eq_true, ↓reduceIte] at hs; cases hs
      · simp only [hk, ↓reduceIte] at hs; cases hs
    · cases hs
  | use ag j =>
    exfalso; simp only [step] at hs; split at hs
    · rename_i st n sc hpc
      by_cases hg : (inRange st n j && sc.all (fun b => decide (j < st + b))) = true
      · simp only [hg, ↓reduceIte, Option.some.injEq] at hs; subst hs; simp at hchg
      · simp only [hg] at hs; cases hs
    · cases hs
  | release ag =>
    exfalso; simp only [step] at hs; split at hs
    · simp only [Option.some.injEq] at hs; subst hs; simp at hchg
    · cases hs
  | free ag =>
    exfalso; simp only [step] at hs; split at hs
    · split at hs
      · simp only [Option.some.injEq] at hs; subst hs; simp at hchg
      · cases hs
    · cases hs
  | drain ag st n =>
    exfalso; simp only [step] at hs; split at hs
    · simp only [Option.some.injEq] at hs; subst hs; simp at hchg
    · cases hs
  | purgeClaim ag ok =>
    exfalso; simp only [step] at hs; split at hs
    · cases ok with
      | false => simp only [Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hs; subst hs; simp at hchg
      | true =>
        simp only [↓reduceIte] at hs; split at hs
        · simp only [Option.some.injEq] at hs; subst hs; simp at hchg
        · cases hs
    · cases hs
  | purgeFree ag =>
    exfalso; simp only [step] at hs; split at hs
    · split at hs
      · simp only [Option.some.injEq] at hs; subst hs; simp at hchg
      · cases hs
    · cases hs
  | setupNext ag rep keep =>
    simp only [step] at hs
    split at hs
    · rename_i st n cmt partly kept iz fresh k hpc
      by_cases hk : k < n
      · simp only [hk, ↓reduceIte, Option.some.injEq] at hs; subst hs
        have e : i = st + k := at_j (st + k) fun j e => by
          simp only
          constructor <;> (split <;> (try split) <;> simp [commitSlice, decommit, e] <;>
            (try split) <;> simp [e])
        subst e; simp only [Act.agent, hpc]; exact ⟨by omega, by omega⟩
      · simp only [hk, ↓reduceIte] at hs; cases hs
    · cases hs
  | commitRest ag j rep =>
    simp only [step] at hs
    split at hs
    · rename_i st n _ _ _ _ _ k hpc
      split at hs
      · rename_i hg
        simp only [Option.some.injEq] at hs; subst hs
        have e : i = j := at_j j fun k e => by simp [commitSlice, e]
        subst e; simp only [Act.agent, hpc]; exact inRange_iff.1 hg.2.2.2.1
      · cases hs
    · cases hs
  | extend ag rep =>
    simp only [step] at hs
    split at hs
    · rename_i st n b hpc
      by_cases hb : b < n
      · simp only [hb, ↓reduceIte, Option.some.injEq] at hs; subst hs
        have e : i = st + b := at_j (st + b) fun k e => by simp [commitSlice, e]
        subst e; simp only [Act.agent, hpc]; exact ⟨by omega, by omega⟩
      · simp only [hb, ↓reduceIte] at hs; cases hs
    · cases hs
  | reconcileNext ag =>
    simp only [step] at hs
    split at hs
    · rename_i st n sc k hpc
      by_cases hk : k < n
      · simp only [hk, ↓reduceIte, Option.some.injEq] at hs; subst hs
        have e : i = st + k := at_j (st + k) fun j e => by
          constructor <;> (split <;> (try split) <;> simp [e])
        subst e; simp only [Act.agent, hpc]; exact ⟨by omega, by omega⟩
      · simp only [hk, ↓reduceIte] at hs; cases hs
    · cases hs
  | scheduleNext ag how keep =>
    simp only [step] at hs
    split at hs
    · rename_i st n k hpc
      split at hs
      · rename_i hg
        simp only [Option.some.injEq] at hs; subst hs
        have e : i = st + k := at_j (st + k) fun j e => by
          cases how <;> cases keep <;> simp only [decommit, Bool.false_eq_true, ↓reduceIte] <;>
            (try split) <;> simp [e]
        subst e; simp only [Act.agent, hpc]; exact ⟨by omega, by omega⟩
      · cases hs
    · cases hs
  | purgeNext ag keep =>
    simp only [step] at hs
    split at hs
    · rename_i st n k hpc
      by_cases hk : k < n
      · simp only [hk, ↓reduceIte, Option.some.injEq] at hs; subst hs
        have e : i = st + k := at_j (st + k) fun j e => by
          constructor <;> ((try split) <;> simp [decommit] <;> (try split) <;>
            simp [e])
        subst e; simp only [Act.agent, hpc]; exact ⟨by omega, by omega⟩
      · simp only [hk, ↓reduceIte] at hs; cases hs
    · cases hs

theorem inRange_mem {st n j : Nat} : inRange st n j = true ↔ j ∈ sliceRange st n := by
  rw [inRange_iff, Arena.mem_sliceRange]

/-- Every step changes who holds which slices by one atomic claim or free of
a run (`Rimalloc.Model.AStep`), or not at all: the atomic claims this model
assumes are the ones `Proofs/Slices.lean` shows the arena implements. -/
theorem commit_refines_slices {c : Cfg} {s s' : State} {a : Act} (h : Reachable c s)
    (hs : step c s a = some s') : s'.owner = s.owner ∨ AStep s.owner s'.owner := by
  have inv := reachable_inv h
  have frees : ∀ ag st n, (∀ j, Covers (s.pc ag) j ↔ st ≤ j ∧ j < st + n) →
      (∀ j, s'.owner j = if inRange st n j then none else s.owner j) → AStep s.owner s'.owner :=
    fun ag st n hcov hown => .free ag st n (fun j => by
      rw [Arena.mem_sliceRange, ← hcov]
      exact ⟨fun ho => inv.owner_covers j ag ho, fun hc => inv.covers_owner ag j hc⟩)
      (fun j => by rw [hown j]; simp only [inRange_mem])
  cases a with
  | claim ag st n cmt =>
    simp only [step] at hs; split at hs
    · rename_i hg
      simp only [Option.some.injEq] at hs; subst hs
      exact .inr (.claim ag st n (fun j hj => by
          simpa using allIn_iff.1 hg.2.2.2 j (Arena.mem_sliceRange.1 hj).1 (Arena.mem_sliceRange.1 hj).2)
        (fun j => by simp only [inRange_mem]))
    · cases hs
  | purgeClaim ag ok =>
    simp only [step] at hs; split at hs
    · rename_i st n hpc
      cases ok with
      | false => simp only [Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hs; subst hs; exact .inl rfl
      | true =>
        simp only [↓reduceIte] at hs; split at hs
        · rename_i hfree
          simp only [Option.some.injEq] at hs; subst hs
          exact .inr (.claim ag st n (fun j hj => by
              simpa using allIn_iff.1 hfree j (Arena.mem_sliceRange.1 hj).1 (Arena.mem_sliceRange.1 hj).2)
            (fun j => by simp only [inRange_mem]))
        · cases hs
    · cases hs
  | free ag =>
    simp only [step] at hs; split at hs
    · rename_i st n k hpc
      split at hs
      · simp only [Option.some.injEq] at hs; subst hs
        exact .inr (frees ag st n (fun j => by rw [hpc]; rfl) (fun j => rfl))
      · cases hs
    · cases hs
  | purgeFree ag =>
    simp only [step] at hs; split at hs
    · rename_i st n k hpc
      split at hs
      · simp only [Option.some.injEq] at hs; subst hs
        exact .inr (frees ag st n (fun j => by rw [hpc]; rfl) (fun j => rfl))
      · cases hs
    · cases hs
  | _ =>
    left
    simp only [step] at hs
    repeat' split at hs
    all_goals first
      | (cases hs; done)
      | (injection hs with hs; subst hs; simp [commitSlice])

end Rimalloc.Model.Commit
