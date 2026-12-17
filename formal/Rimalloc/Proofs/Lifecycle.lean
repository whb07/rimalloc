import Rimalloc.Model.Lifecycle

/-!
# Page queues: what holds (L1.5)

For any number of pages and size classes, every reachable state of
`Model/Lifecycle.lean` satisfies `Inv`:

* `in_one_queue`: an owned page is in exactly one queue, which lists no page
  twice, and
  that queue is its own or the full queue (`Inv.home`);
* `in_full_iff`: the in-full flag is set exactly when the page is in the full
  queue, so `QueuedPage::into_full` / `unfull` and `remove` keep it exact;
* `direct_first`: the direct cache names each small size class's first page,
  so syncing only when `unlink_node` / `push_back_node` report a changed
  first page (and always after `push_front_node`) is enough.

`others_kept` is the rule the page proofs rely on: an operation on one page
leaves every other page's mode, queue, flag and countdown alone, so every
`Proof` of another page (`Proof.holds`) still holds (`proof_kept`,
`proofs_survive`). Only operations that may act on any page (selecting
from a queue, collecting retired pages, abandoning full pages, teardown) can
break a proof the caller holds.
-/

namespace Rimalloc.Model.Lifecycle

open Rimalloc.Model (upd upd_same upd_ne upd_apply)

variable {c : Cfg}

/-! ## The primitives change only the queues and the direct cache -/

section prim
variable {s : State} {q p : Nat}

@[simp] theorem sync_mode : (s.sync c q).mode = s.mode := by unfold State.sync; split <;> rfl
@[simp] theorem sync_home : (s.sync c q).home = s.home := by unfold State.sync; split <;> rfl
@[simp] theorem sync_loc : (s.sync c q).loc = s.loc := by unfold State.sync; split <;> rfl
@[simp] theorem sync_inFull : (s.sync c q).inFull = s.inFull := by unfold State.sync; split <;> rfl
@[simp] theorem sync_retire : (s.sync c q).retire = s.retire := by unfold State.sync; split <;> rfl
@[simp] theorem sync_queues : (s.sync c q).queues = s.queues := by unfold State.sync; split <;> rfl

@[simp] theorem unlink_mode : (s.unlink c q p).mode = s.mode := by unfold State.unlink; split <;> simp
@[simp] theorem unlink_home : (s.unlink c q p).home = s.home := by unfold State.unlink; split <;> simp
@[simp] theorem unlink_loc : (s.unlink c q p).loc = s.loc := by unfold State.unlink; split <;> simp
@[simp] theorem unlink_inFull : (s.unlink c q p).inFull = s.inFull := by
  unfold State.unlink; split <;> simp
@[simp] theorem unlink_retire : (s.unlink c q p).retire = s.retire := by
  unfold State.unlink; split <;> simp
@[simp] theorem unlink_queues : (s.unlink c q p).queues = upd s.queues q ((s.queues q).erase p) := by
  unfold State.unlink; split <;> simp

@[simp] theorem pushBack_mode : (s.pushBack c q p).mode = s.mode := by
  unfold State.pushBack; split <;> simp
@[simp] theorem pushBack_home : (s.pushBack c q p).home = s.home := by
  unfold State.pushBack; split <;> simp
@[simp] theorem pushBack_loc : (s.pushBack c q p).loc = s.loc := by
  unfold State.pushBack; split <;> simp
@[simp] theorem pushBack_inFull : (s.pushBack c q p).inFull = s.inFull := by
  unfold State.pushBack; split <;> simp
@[simp] theorem pushBack_retire : (s.pushBack c q p).retire = s.retire := by
  unfold State.pushBack; split <;> simp
@[simp] theorem pushBack_queues : (s.pushBack c q p).queues = upd s.queues q (s.queues q ++ [p]) := by
  unfold State.pushBack; split <;> simp

@[simp] theorem pushFront_mode : (s.pushFront c q p).mode = s.mode := by simp [State.pushFront]
@[simp] theorem pushFront_home : (s.pushFront c q p).home = s.home := by simp [State.pushFront]
@[simp] theorem pushFront_loc : (s.pushFront c q p).loc = s.loc := by simp [State.pushFront]
@[simp] theorem pushFront_inFull : (s.pushFront c q p).inFull = s.inFull := by
  simp [State.pushFront]
@[simp] theorem pushFront_retire : (s.pushFront c q p).retire = s.retire := by
  simp [State.pushFront]
@[simp] theorem pushFront_queues : (s.pushFront c q p).queues = upd s.queues q (p :: s.queues q) := by
  simp [State.pushFront]

end prim

/-! ## The direct cache -/

def DirectOk (c : Cfg) (s : State) : Prop :=
  ∀ q, c.direct q = true → s.direct q = (s.queues q).head?

theorem head?_erase_of_ne {l : List Nat} {p : Nat} (h : l.head? ≠ some p) :
    (l.erase p).head? = l.head? := by
  cases l with
  | nil => rfl
  | cons a t =>
    have : a ≠ p := fun e => h (by simp [e])
    simp [beq_iff_eq, this]

theorem head?_append_of_ne_nil {l : List Nat} {p : Nat} (h : l ≠ []) : (l ++ [p]).head? = l.head? := by
  cases l with
  | nil => exact absurd rfl h
  | cons a t => rfl

theorem DirectOk.of_eq {s s' : State} (h : DirectOk c s) (hq : s'.queues = s.queues)
    (hd : s'.direct = s.direct) : DirectOk c s' := by
  intro q hq'; rw [hq, hd]; exact h q hq'

/-- A sync of `q` repairs `q`. -/
theorem DirectOk.sync {s : State} {q : Nat}
    (h : ∀ q', q' ≠ q → c.direct q' = true → s.direct q' = (s.queues q').head?) :
    DirectOk c (s.sync c q) := by
  intro q' hq'
  unfold State.sync
  cases hd : c.direct q
  · exact h q' (fun e => by subst e; simp [hd] at hq') hq'
  · simp only [↓reduceIte]
    by_cases e : q' = q
    · subst e; simp
    · simp only [upd_ne _ _ e]; exact h q' e hq'

theorem DirectOk.unlink {s : State} {q p : Nat} (hd : DirectOk c s) : DirectOk c (s.unlink c q p) := by
  unfold State.unlink
  split
  · apply DirectOk.sync
    intro q' e hq'; simp only [upd_ne _ _ e]; exact hd q' hq'
  · rename_i hh
    intro q' hq'
    by_cases e : q' = q
    · subst e; simp only [upd_same]; rw [head?_erase_of_ne hh]; exact hd q' hq'
    · simp only [upd_ne _ _ e]; exact hd q' hq'

theorem DirectOk.pushBack {s : State} {q p : Nat} (hd : DirectOk c s) :
    DirectOk c (s.pushBack c q p) := by
  unfold State.pushBack
  split
  · apply DirectOk.sync
    intro q' e hq'; simp only [upd_ne _ _ e]; exact hd q' hq'
  · rename_i hh
    intro q' hq'
    by_cases e : q' = q
    · subst e; simp only [upd_same]; rw [head?_append_of_ne_nil hh]; exact hd q' hq'
    · simp only [upd_ne _ _ e]; exact hd q' hq'

theorem DirectOk.pushFront {s : State} {q p : Nat} (hd : DirectOk c s) :
    DirectOk c (s.pushFront c q p) := by
  apply DirectOk.sync
  intro q' e hq'; simp only [upd_ne _ _ e]; exact hd q' hq'

/-! ## Queue membership -/

theorem mem_unlink {s : State} {q p x q' : Nat} (hn : (s.queues q).Nodup) :
    x ∈ (s.unlink c q p).queues q' ↔ (x ∈ s.queues q' ∧ ¬(q' = q ∧ x = p)) := by
  simp only [unlink_queues]
  by_cases e : q' = q
  · subst e; simp only [upd_same, hn.mem_erase_iff, true_and]; exact and_comm
  · simp [upd, e]

theorem mem_pushBack {s : State} {q p x q' : Nat} :
    x ∈ (s.pushBack c q p).queues q' ↔ (x ∈ s.queues q' ∨ (q' = q ∧ x = p)) := by
  simp only [pushBack_queues]
  by_cases e : q' = q
  · subst e; simp
  · simp [upd, e]

theorem mem_pushFront {s : State} {q p x q' : Nat} :
    x ∈ (s.pushFront c q p).queues q' ↔ (x ∈ s.queues q' ∨ (q' = q ∧ x = p)) := by
  simp only [pushFront_queues]
  by_cases e : q' = q
  · subst e; simp [or_comm]
  · simp [upd, e]

theorem nodup_unlink {s : State} {q p : Nat} (hn : ∀ q, (s.queues q).Nodup) :
    ∀ q', ((s.unlink c q p).queues q').Nodup := by
  intro q'
  simp only [unlink_queues]
  by_cases e : q' = q
  · subst e; simp only [upd_same]; exact (hn q').erase p
  · simp only [upd_ne _ _ e]; exact hn q'

theorem nodup_pushBack {s : State} {q p : Nat} (hn : ∀ q, (s.queues q).Nodup) (hp : p ∉ s.queues q) :
    ∀ q', ((s.pushBack c q p).queues q').Nodup := by
  intro q'
  simp only [pushBack_queues]
  by_cases e : q' = q
  · subst e; simp only [upd_same]
    exact List.nodup_append.2 ⟨hn q', by simp, fun a ha b hb => by
      simp only [List.mem_singleton] at hb; subst hb; exact fun e => hp (e ▸ ha)⟩
  · simp only [upd_ne _ _ e]; exact hn q'

theorem nodup_pushFront {s : State} {q p : Nat} (hn : ∀ q, (s.queues q).Nodup) (hp : p ∉ s.queues q) :
    ∀ q', ((s.pushFront c q p).queues q').Nodup := by
  intro q'
  simp only [pushFront_queues]
  by_cases e : q' = q
  · subst e; simp only [upd_same]; exact List.nodup_cons.2 ⟨hp, hn q'⟩
  · simp only [upd_ne _ _ e]; exact hn q'

/-! ## The invariant -/

structure Inv (c : Cfg) (s : State) : Prop where
  mem : ∀ x q, x ∈ s.queues q ↔ (s.mode x = .owned ∧ s.loc x = q)
  nodup : ∀ q, (s.queues q).Nodup
  flag : ∀ x, s.inFull x = true ↔ (s.mode x = .owned ∧ s.loc x = c.full)
  home : ∀ x, s.mode x = .owned →
    1 ≤ s.home x ∧ s.home x ≤ c.huge ∧ (s.loc x = s.home x ∨ s.loc x = c.full)
  direct : DirectOk c s

theorem inv_init : Inv c State.init where
  mem := by simp [State.init]
  nodup := by simp [State.init]
  flag := by simp [State.init]
  home := by simp [State.init]
  direct := by intro q _; rfl

theorem huge_lt_full : c.huge < c.full := by simp [Cfg.huge, Cfg.full]

/-- A page the heap does not own is in no queue. -/
theorem Inv.not_mem {s : State} (inv : Inv c s) {p q : Nat} (h : s.mode p ≠ .owned) :
    p ∉ s.queues q := fun hm => h ((inv.mem p q).1 hm).1

theorem Inv.retire {s : State} (inv : Inv c s) (r : Nat → Nat) : Inv c { s with retire := r } :=
  ⟨inv.mem, inv.nodup, inv.flag, inv.home, inv.direct⟩

/-- A page the heap did not own joins queue `q` (its home), given what the
new state looks like. -/
theorem Inv.join {s s' : State} (inv : Inv c s) {p q : Nat} (hout : s.mode p ≠ .owned)
    (hq1 : 1 ≤ q) (hq2 : q ≤ c.huge)
    (hmem : ∀ x q', x ∈ s'.queues q' ↔ (x ∈ s.queues q' ∨ (q' = q ∧ x = p)))
    (hnodup : ∀ q', (s'.queues q').Nodup)
    (hmode : ∀ x, s'.mode x = if x = p then .owned else s.mode x)
    (hloc : ∀ x, s'.loc x = if x = p then q else s.loc x)
    (hfl : ∀ x, s'.inFull x = if x = p then false else s.inFull x)
    (hhome : ∀ x, s'.home x = if x = p then q else s.home x)
    (hdir : DirectOk c s') : Inv c s' := by
  have hq : q ≠ c.full := by have := @huge_lt_full c; omega
  refine ⟨fun x q' => ?_, hnodup, fun x => ?_, fun x => ?_, hdir⟩
  · rw [hmem, hmode, hloc]
    by_cases e : x = p
    · subst e
      simp only [↓reduceIte, true_and, and_true]
      exact ⟨fun h => h.elim (fun h => absurd h (inv.not_mem hout)) (fun h => h.symm),
        fun h => Or.inr h.symm⟩
    · simp only [e, ↓reduceIte, and_false, or_false]; exact inv.mem x q'
  · rw [hfl, hmode, hloc]
    by_cases e : x = p
    · subst e; simp [hq]
    · simp only [e, ↓reduceIte]; exact inv.flag x
  · rw [hmode, hloc, hhome]
    by_cases e : x = p
    · subst e; simp [hq1, hq2]
    · simp only [e, ↓reduceIte]; exact inv.home x

/-- An owned page moves from its queue to queue `q1` (its home or the full
queue), given what the new state looks like; the flag follows the queue. -/
theorem Inv.relink {s s' : State} (inv : Inv c s) {p q1 : Nat} (hown : s.mode p = .owned)
    (hq1 : q1 = s.home p ∨ q1 = c.full)
    (hmem : ∀ x q', x ∈ s'.queues q' ↔
      ((x ∈ s.queues q' ∧ ¬(q' = s.loc p ∧ x = p)) ∨ (q' = q1 ∧ x = p)))
    (hnodup : ∀ q', (s'.queues q').Nodup)
    (hmode : ∀ x, s'.mode x = s.mode x)
    (hloc : ∀ x, s'.loc x = if x = p then q1 else s.loc x)
    (hfl : ∀ x, s'.inFull x = if x = p then decide (q1 = c.full) else s.inFull x)
    (hhome : ∀ x, s'.home x = s.home x)
    (hdir : DirectOk c s') : Inv c s' := by
  refine ⟨fun x q' => ?_, hnodup, fun x => ?_, fun x => ?_, hdir⟩
  · rw [hmem, hmode, hloc]
    by_cases e : x = p
    · subst e
      simp only [↓reduceIte, and_true, hown, true_and]
      have hin : x ∈ s.queues q' ↔ q' = s.loc x := by rw [inv.mem]; simp [hown, eq_comm]
      rw [hin]
      constructor
      · rintro (⟨h1, h2⟩ | h)
        · exact absurd h1 h2
        · exact h.symm
      · intro h; exact Or.inr h.symm
    · simp only [e, ↓reduceIte, and_false, or_false, not_false_eq_true, and_true]
      exact inv.mem x q'
  · rw [hfl, hmode, hloc]
    by_cases e : x = p
    · subst e; simp [hown]
    · simp only [e, ↓reduceIte]; exact inv.flag x
  · rw [hmode, hloc, hhome]
    by_cases e : x = p
    · subst e
      obtain ⟨h1, h2, _⟩ := inv.home x hown
      intro _; simp only [↓reduceIte]; exact ⟨h1, h2, hq1⟩
    · simp only [e, ↓reduceIte]; exact inv.home x

/-- An owned page leaves its queue and the heap. -/
theorem Inv.leave {s : State} (inv : Inv c s) {p : Nat} {m : Mode} (hm : m ≠ .owned) :
    Inv c (s.leave c p m) := by
  have hmode : ∀ x, (s.leave c p m).mode x = if x = p then m else s.mode x := by
    intro x; simp [State.leave, upd_apply]
  have hloc : ∀ x, (s.leave c p m).loc x = if x = p then 0 else s.loc x := by
    intro x; simp [State.leave, upd_apply]
  have hfl : ∀ x, (s.leave c p m).inFull x = if x = p then false else s.inFull x := by
    intro x; simp [State.leave, upd_apply]
  have hq : ∀ q', (s.leave c p m).queues q' = (s.unlink c (s.loc p) p).queues q' := fun _ => rfl
  constructor
  · intro x q'
    rw [hq, mem_unlink (inv.nodup _), hmode, hloc]
    by_cases e : x = p
    · subst e
      simp only [↓reduceIte, and_true]
      constructor
      · rintro ⟨hm', hne⟩; exact absurd ((inv.mem x q').1 hm').2.symm hne
      · rintro ⟨h, _⟩; exact absurd h hm
    · simp only [e, ↓reduceIte, and_false, not_false_eq_true, and_true]; exact inv.mem x q'
  · intro q'; rw [hq]; exact nodup_unlink inv.nodup q'
  · intro x; rw [hfl, hmode, hloc]
    by_cases e : x = p
    · subst e; simp [hm]
    · simp only [e, ↓reduceIte]; exact inv.flag x
  · intro x; rw [hmode, hloc]
    by_cases e : x = p
    · subst e; simp [hm]
    · simp only [e, ↓reduceIte]; simpa [State.leave] using inv.home x
  · exact (inv.direct.unlink (q := s.loc p) (p := p)).of_eq rfl rfl

/-- The page is in its own queue, not the full one, so its flag is clear. -/
theorem Inv.home_not_full {s : State} (inv : Inv c s) {p : Nat} (hown : s.mode p = .owned)
    (hl : s.loc p = s.home p) : s.home p ≠ c.full ∧ s.inFull p = false := by
  have h2 := (inv.home p hown).2.1
  have := @huge_lt_full c
  refine ⟨by omega, ?_⟩
  cases e : s.inFull p
  · rfl
  · have := ((inv.flag p).1 e).2; omega

theorem step_inv {s s' : State} {a : Act} (inv : Inv c s) (h : step c s a = some s') : Inv c s' := by
  cases a with
  | fresh p q =>
    simp only [step] at h
    split at h
    · rename_i hg; simp only [Option.some.injEq] at h; subst h
      have hout : s.mode p ≠ .owned := by simp [hg.1]
      exact inv.join hout hg.2.1 hg.2.2 (fun x q' => by rw [mem_pushFront]; rfl)
        (nodup_pushFront inv.nodup (inv.not_mem hout))
        (fun x => by simp [State.place, upd_apply]) (fun x => by simp [State.place, upd_apply])
        (fun x => by simp [State.place, upd_apply]) (fun x => by simp [State.place, upd_apply])
        (DirectOk.pushFront (inv.direct.of_eq rfl rfl))
    · cases h
  | reclaim p q =>
    simp only [step] at h
    split at h
    · rename_i hg; simp only [Option.some.injEq] at h; subst h
      exact inv.join hg.1 hg.2.1 hg.2.2 (fun x q' => by rw [mem_pushBack]; rfl)
        (nodup_pushBack inv.nodup (inv.not_mem hg.1))
        (fun x => by simp [State.place, upd_apply]) (fun x => by simp [State.place, upd_apply])
        (fun x => by simp [State.place, upd_apply]) (fun x => by simp [State.place, upd_apply])
        (DirectOk.pushBack (inv.direct.of_eq rfl rfl))
    · cases h
  | select p =>
    simp only [step] at h
    split at h
    · rename_i hg; simp only [Option.some.injEq] at h; subst h
      have inv' := inv.retire (upd s.retire p 0)
      split
      · exact inv'
      · obtain ⟨-, hf⟩ := inv.home_not_full hg.1 hg.2
        have hn := nodup_unlink (c := c) (q := s.home p) (p := p) inv'.nodup
        have hnm : p ∉ ((({ s with retire := upd s.retire p 0 } : State).unlink c (s.home p)
            p).queues (s.home p)) := by
          rw [mem_unlink (inv'.nodup _)]; simp
        refine inv'.relink (p := p) (q1 := s.home p) hg.1 (Or.inl rfl)
          (fun x q' => by rw [mem_pushFront, mem_unlink (inv'.nodup _)]; simp only [hg.2])
          (nodup_pushFront hn hnm) (fun x => by simp) (fun x => ?_) (fun x => ?_)
          (fun x => by simp) (inv'.direct.unlink.pushFront)
        · simp only [pushFront_loc, unlink_loc]; split <;> simp_all
        · simp only [pushFront_inFull, unlink_inFull]
          split
          · rename_i e; subst e; have := (inv.home_not_full hg.1 hg.2).1; simp [hf, this]
          · rfl
    · cases h
  | toFull p =>
    simp only [step] at h
    split at h
    · rename_i hg; simp only [Option.some.injEq] at h; subst h
      obtain ⟨hne, -⟩ := inv.home_not_full hg.1 hg.2
      have hn := nodup_unlink (c := c) (q := s.home p) (p := p) inv.nodup
      have hnm : p ∉ (s.unlink c (s.home p) p).queues c.full := by
        rw [mem_unlink (inv.nodup _)]; intro ⟨hm, _⟩
        exact hne (hg.2 ▸ ((inv.mem p _).1 hm).2)
      exact inv.relink (p := p) (q1 := c.full) hg.1 (Or.inr rfl)
        (fun x q' => by
          simp only [State.move, State.place, mem_pushBack, mem_unlink (inv.nodup _), hg.2])
        (fun q' => nodup_pushBack hn hnm q')
        (fun x => by by_cases e : x = p <;> simp [State.move, State.place, upd_apply, e, hg.1])
        (fun x => by simp [State.move, State.place, upd_apply])
        (fun x => by simp [State.move, State.place, upd_apply])
        (fun x => by simp [State.move, State.place])
        ((inv.direct.unlink.pushBack).of_eq rfl rfl)
    · cases h
  | unfull p =>
    simp only [step] at h
    split at h
    · rename_i hg; simp only [Option.some.injEq] at h; subst h
      have h2 := (inv.home p hg.1).2.1
      have := @huge_lt_full c
      have hne : s.home p ≠ c.full := by omega
      have hn := nodup_unlink (c := c) (q := c.full) (p := p) inv.nodup
      have hnm : p ∉ (s.unlink c c.full p).queues (s.home p) := by
        rw [mem_unlink (inv.nodup _)]; intro ⟨hm, _⟩
        exact hne (hg.2 ▸ ((inv.mem p _).1 hm).2).symm
      exact inv.relink (p := p) (q1 := s.home p) hg.1 (Or.inl rfl)
        (fun x q' => by
          simp only [State.move, State.place, mem_pushBack, mem_unlink (inv.nodup _), hg.2])
        (fun q' => nodup_pushBack hn hnm q')
        (fun x => by by_cases e : x = p <;> simp [State.move, State.place, upd_apply, e, hg.1])
        (fun x => by simp [State.move, State.place, upd_apply])
        (fun x => by simp [State.move, State.place, upd_apply, hne])
        (fun x => by simp [State.move, State.place])
        ((inv.direct.unlink.pushBack).of_eq rfl rfl)
    · cases h
  | destroy p =>
    simp only [step] at h
    split at h
    · simp only [Option.some.injEq] at h; subst h; exact inv.leave (by simp)
    · cases h
  | abandon p =>
    simp only [step] at h
    split at h
    · simp only [Option.some.injEq] at h; subst h; exact inv.leave (by simp)
    · cases h
  | retire p n =>
    simp only [step] at h
    split at h
    · simp only [Option.some.injEq] at h; subst h; exact inv.retire _
    · cases h
  | unretire p =>
    simp only [step] at h
    split at h
    · simp only [Option.some.injEq] at h; subst h; exact inv.retire _
    · cases h
  | tick p =>
    simp only [step] at h
    split at h
    · simp only [Option.some.injEq] at h; subst h; exact inv.retire _
    · cases h
  | teardown =>
    simp only [step, Option.some.injEq] at h; subst h
    refine ⟨?_, ?_, ?_, ?_, ?_⟩
    · intro x q; simp only [List.not_mem_nil, false_iff, not_and]
      intro hx; split at hx <;> simp_all
    · intro q; exact List.nodup_nil
    · intro x; simp only [Bool.false_eq_true, false_iff, not_and]
      intro hx; split at hx <;> simp_all
    · intro x hx; dsimp only at hx; split at hx <;> simp_all
    · intro q _; rfl

/-! ## What the invariant gives -/

inductive Reachable (c : Cfg) : State → Prop
  | init : Reachable c State.init
  | step {s s' : State} {a : Act} : Reachable c s → step c s a = some s' → Reachable c s'

theorem reachable_inv {s : State} (h : Reachable c s) : Inv c s := by
  induction h with
  | init => exact inv_init
  | step _ hs ih => exact step_inv ih hs

/-- An owned page is in exactly one queue: its own or the full queue. -/
theorem in_one_queue {s : State} (h : Reachable c s) {p : Nat} (hp : s.mode p = .owned) :
    (∀ q, p ∈ s.queues q ↔ q = s.loc p) ∧ (s.queues (s.loc p)).Nodup ∧
      (s.loc p = s.home p ∨ s.loc p = c.full) := by
  have inv := reachable_inv h
  exact ⟨fun q => by rw [inv.mem]; simp [hp, eq_comm], inv.nodup _, (inv.home p hp).2.2⟩

/-- The in-full flag is set exactly for the pages in the full queue. -/
theorem in_full_iff {s : State} (h : Reachable c s) (p : Nat) :
    s.inFull p = true ↔ p ∈ s.queues c.full := by
  have inv := reachable_inv h
  rw [inv.flag, inv.mem]

/-- The direct cache names each small size class's first page. -/
theorem direct_first {s : State} (h : Reachable c s) {q : Nat} (hq : c.direct q = true) :
    s.direct q = (s.queues q).head? :=
  (reachable_inv h).direct q hq

/-! ## Proofs about one page survive operations on others -/

/-- An operation on page `t` leaves every other page's mode, home, queue,
flag and countdown alone. -/
theorem others_kept {s s' : State} {a : Act} {t p : Nat} (h : step c s a = some s')
    (ht : a.page = some t) (hne : t ≠ p) :
    s'.mode p = s.mode p ∧ s'.home p = s.home p ∧ s'.loc p = s.loc p ∧
      s'.inFull p = s.inFull p ∧ s'.retire p = s.retire p := by
  have hp : p ≠ t := Ne.symm hne
  cases a with
  | teardown => simp [Act.page] at ht
  | _ =>
    simp only [Act.page, Option.some.injEq] at ht; subst ht
    simp only [step] at h
    split at h <;> (try split at h) <;> (try cases h) <;>
      (try (simp only [Option.some.injEq] at h; subst h)) <;>
      (try split) <;>
      simp [State.place, State.leave, State.move, upd_ne _ _ hp]

/-- The page proofs of `src/allocator/page/states.rs` and `queues.rs`, as
facts about one page. -/
inductive Proof
  | active
  | full
  | queuedNormal (q : Nat)
  | queuedFull
  | retired
  | ownedAbandoned

def Proof.holds (c : Cfg) (s : State) (p : Nat) : Proof → Prop
  | .active => s.mode p = .owned ∧ s.inFull p = false
  | .full => s.mode p = .owned ∧ s.inFull p = true
  | .queuedNormal q => s.mode p = .owned ∧ s.loc p = q ∧ q ≠ c.full
  | .queuedFull => s.mode p = .owned ∧ s.loc p = c.full
  | .retired => s.mode p = .owned ∧ 0 < s.retire p
  | .ownedAbandoned => s.mode p = .abandoned

theorem proof_kept {s s' : State} {a : Act} {t p : Nat} (h : step c s a = some s')
    (ht : a.page = some t) (hne : t ≠ p) (k : Proof) (hk : k.holds c s p) : k.holds c s' p := by
  obtain ⟨h1, -, h3, h4, h5⟩ := others_kept h ht hne
  cases k <;> simp only [Proof.holds, h1, h3, h4, h5] at hk ⊢ <;> exact hk

/-- Steps from `s` to `s'` through `acts`. -/
inductive Steps (c : Cfg) : State → List Act → State → Prop
  | nil {s : State} : Steps c s [] s
  | cons {s s' s'' : State} {a : Act} {acts : List Act} :
      step c s a = some s' → Steps c s' acts s'' → Steps c s (a :: acts) s''

/-- The rule the heap token of the Rust redesign implements: a proof about
page `p` holds after any run of operations, each on a page other than `p`. -/
theorem proofs_survive {s s' : State} {acts : List Act} {p : Nat} (h : Steps c s acts s')
    (hacts : ∀ a ∈ acts, ∃ t, a.page = some t ∧ t ≠ p) (k : Proof) (hk : k.holds c s p) :
    k.holds c s' p := by
  induction h with
  | nil => exact hk
  | cons hs _ ih =>
    obtain ⟨t, ht, hne⟩ := hacts _ (List.mem_cons_self ..)
    exact ih (fun a ha => hacts a (List.mem_cons_of_mem _ ha)) (proof_kept hs ht hne k hk)

end Rimalloc.Model.Lifecycle
