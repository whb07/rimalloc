import Rimalloc.Model.Bitmap

/-!
# L3c: claims are exclusive, and the chunkmap never hides a set bit

For any chunk size and any number of agents (`reachable_inv`):

* `claim_takes_free`: a claim succeeds only on bits that are set, so never on
  a bit someone holds;
* `published`: every set bit is published, either by the chunkmap word (its
  bit set, its message reaching the write that last set the bit) or by an
  agent mid-operation that has seen that write and will write the chunkmap
  bit;
* `quiescent_marked`: when no agent is mid-operation, a chunk with a set bit
  has its chunkmap bit set, so every search finds it.

The argument for the empty check: its chunkmap clear is an `AcqRel`
read-modify-write, so it gains everything the chunkmap word publishes, which
covers every set bit not owed by someone else; its re-read then reads, for
each such bit, a write from the bit's last set on, which has the bit set.
-/

namespace Rimalloc.Model.Bitmap

open Rimalloc.Model (upd upd_same upd_ne upd_apply)

/-! ## The newest writes -/

theorem runLen_le (b : Nat) (l : List Val) : runLen b l ≤ l.length := by
  induction l with
  | nil => simp [runLen]
  | cons v vs ih => simp only [runLen, List.length_cons]; split <;> omega

/-- The newest `runLen` writes have the bit set. -/
theorem runLen_get {b : Nat} {l : List Val} {p : Nat} (d : Val) (h : p < runLen b l) :
    (l.getD p d) b = true := by
  induction l generalizing p with
  | nil => simp [runLen] at h
  | cons v vs ih =>
    simp only [runLen] at h
    split at h
    · rename_i hv
      cases p with
      | zero => simpa using hv
      | succ p => simpa using ih (by omega)
    · omega

/-- Appending a write that keeps the bit set keeps where it was last set. -/
theorem lastSet_cons_keep {b : Nat} {v : Val} {l : List Val} (hv : v b = true)
    (hh : (l.headD fun _ => false) b = true) :
    (v :: l).length - runLen b (v :: l) = l.length - runLen b l := by
  cases l with
  | nil => simp at hh
  | cons u us =>
    have := runLen_le b us
    simp at hh
    simp only [runLen, hv, hh, ↓reduceIte, List.length_cons]
    omega

/-- Appending a write that sets a clear bit: it was last set by this write. -/
theorem lastSet_cons_new {b : Nat} {v : Val} {l : List Val} (hv : v b = true)
    (hh : (l.headD fun _ => false) b = false) :
    (v :: l).length - runLen b (v :: l) = l.length := by
  cases l with
  | nil => simp [runLen, hv]
  | cons u us =>
    simp at hh
    simp [runLen, hv, hh]

/-- A write from where a set bit was last set on has the bit set. -/
theorem at_set {s : State} {w b j : Nat} (hset : s.val w b = true) (hne : s.hist w ≠ [])
    (hj : s.lastSet w b ≤ j) (hjl : j < s.len w) : (s.at w j) b = true := by
  simp only [State.at]
  apply runLen_get
  simp only [State.lastSet, State.len] at hj hjl ⊢
  have := runLen_le b (s.hist w)
  cases hl : s.hist w with
  | nil => exact absurd hl hne
  | cons v vs =>
    rw [hl] at hj hjl
    simp only [List.length_cons] at hj hjl ⊢
    have : runLen b (v :: vs) ≥ 1 := by
      simp only [State.val, hl, List.headD_cons] at hset; simp [runLen, hset]
    omega

/-! ## The invariant -/

/-- An agent in phase `p` will write the chunkmap bit, having seen a write of
word `w` it would see again. -/
def PcCovers : Pc → Nat → Prop
  | .freeing _ _, _ | .recheck, _ | .remark, _ => True
  | .check2 j seen, w => j ≤ w ∨ seen = true
  | _, _ => False

/-- Agent `a` has seen write `k` of word `w` and will write the chunkmap bit. -/
def Covers (s : State) (a w k : Nat) : Prop := k ≤ s.view a w ∧ PcCovers (s.pc a) w

/-- A set bit is published: by the chunkmap word, or by an agent that owes a
chunkmap write. -/
def Published (s : State) (w b : Nat) : Prop :=
  (s.cm = true ∧ s.lastSet w b ≤ s.msg w) ∨ ∃ a, Covers s a w (s.lastSet w b)

structure Inv (c : Cfg) (s : State) : Prop where
  nonempty : ∀ w, s.hist w ≠ []
  view_lt : ∀ a w, s.view a w < s.len w
  msg_lt : ∀ w, s.msg w < s.len w
  in_chunk : ∀ w b, s.val w b = true → w < c.nw ∧ b < c.bits
  held_clear : ∀ w b a, s.owner w b = some a → s.val w b = false
  check1_lt : ∀ a k seen, s.pc a = .check1 k seen → k < c.nw
  check2_lt : ∀ a k seen, s.pc a = .check2 k seen → k < c.nw
  clearing_nw : ∀ a, s.pc a = .clearing → 0 < c.nw
  claiming_ok : ∀ a w1 m1 m2, s.pc a = .claiming w1 m1 m2 →
    w1 + 1 < c.nw ∧ (∀ b, m1 b = true → b < c.bits ∧ s.owner w1 b = some a) ∧
    (∀ b, m2 b = true → b < c.bits)
  published : ∀ w b, s.val w b = true → Published s w b

theorem inv_init (c : Cfg) (v0 : Nat → Val) (owner : Nat → Nat → Option Agent)
    (hheld : ∀ w b a, owner w b = some a → v0 w b = false) :
    Inv c (State.init c v0 owner) := by
  refine ⟨fun w => by simp [State.init], fun a w => by simp [State.init, State.len],
    fun w => by simp [State.init, State.len], fun w b h => ?_, fun w b a h => ?_,
    fun a k seen h => by simp [State.init] at h, fun a k seen h => by simp [State.init] at h,
    fun a h => by simp [State.init] at h, fun a w1 m1 m2 h => by simp [State.init] at h,
    fun w b h => ?_⟩
  · simp [State.init, State.val, Val.inChunk] at h; exact ⟨h.1, h.2.2⟩
  · simp [State.init, State.val, Val.inChunk, hheld w b a h]
  · left
    simp only [State.init, State.val, List.headD_cons] at h
    simp [State.init, State.lastSet, State.len, runLen, h]

/-- A step that writes no chunk word and gives no bit away keeps `Inv`, given
that set bits stay published. -/
theorem Inv.noWrite {c : Cfg} {s s' : State} (inv : Inv c s)
    (hh : s'.hist = s.hist) (ho : s'.owner = s.owner)
    (hview : ∀ a w, s'.view a w < s.len w) (hmsg : ∀ w, s'.msg w < s.len w)
    (hc1 : ∀ a k seen, s'.pc a = .check1 k seen → k < c.nw)
    (hc2 : ∀ a k seen, s'.pc a = .check2 k seen → k < c.nw)
    (hclr : ∀ a, s'.pc a = .clearing → 0 < c.nw)
    (hcl : ∀ a w1 m1 m2, s'.pc a = .claiming w1 m1 m2 → s.pc a = .claiming w1 m1 m2)
    (hpub : ∀ w b, s.val w b = true → Published s w b → Published s' w b) : Inv c s' := by
  have hval : ∀ w, s'.val w = s.val w := fun w => by simp [State.val, hh]
  have hlen : ∀ w, s'.len w = s.len w := fun w => by simp [State.len, hh]
  refine ⟨fun w => by rw [hh]; exact inv.nonempty w, fun a w => by rw [hlen]; exact hview a w,
    fun w => by rw [hlen]; exact hmsg w, fun w b h => inv.in_chunk w b (by rwa [hval] at h),
    fun w b a h => by rw [hval]; exact inv.held_clear w b a (by rwa [ho] at h), hc1, hc2, hclr,
    fun a w1 m1 m2 h => by rw [ho]; exact inv.claiming_ok a w1 m1 m2 (hcl a w1 m1 m2 h),
    fun w b h => hpub w b (by rwa [hval] at h) (inv.published w b (by rwa [hval] at h))⟩

/-! ## Steps that write the chunkmap bit -/

/-- Setting the chunkmap bit (the end of a free, a restore, a re-mark) keeps
`Inv`, whatever the agent owed: the chunkmap word now publishes its view. -/
theorem Inv.markSet {c : Cfg} {s : State} (inv : Inv c s) (a : Agent)
    (hnc : ∀ w1 m1 m2, s.pc a ≠ .claiming w1 m1 m2) :
    Inv c { s.cmRmw a true with pc := upd s.pc a .idle } := by
  have other : ∀ b, b ≠ a → (upd s.pc a Pc.idle) b = s.pc b := fun b e => by simp [e]
  have self : (upd s.pc a Pc.idle) a = .idle := by simp
  refine inv.noWrite rfl rfl (fun b w => ?_) (fun w => ?_) (fun b k seen h => ?_)
    (fun b k seen h => ?_) (fun b h => ?_) (fun b w1 m1 m2 h => ?_) (fun w bt _ hp => ?_)
  · simp only [State.cmRmw, upd_apply]
    split
    · exact Nat.max_lt.2 ⟨inv.view_lt _ w, inv.msg_lt w⟩
    · exact inv.view_lt b w
  · exact Nat.max_lt.2 ⟨inv.view_lt a w, inv.msg_lt w⟩
  · by_cases e : b = a
    · subst e; simp at h
    · exact inv.check1_lt b k seen (by rw [← other b e]; exact h)
  · by_cases e : b = a
    · subst e; simp at h
    · exact inv.check2_lt b k seen (by rw [← other b e]; exact h)
  · by_cases e : b = a
    · subst e; simp at h
    · exact inv.clearing_nw b (by rw [← other b e]; exact h)
  · by_cases e : b = a
    · subst e; simp at h
    · rw [← other b e]; exact h
  · rcases hp with ⟨_, hk⟩ | ⟨a', hk, hpc⟩
    · left; simp only [State.cmRmw, State.lastSet, State.len, View.join] at hk ⊢
      exact ⟨trivial, by omega⟩
    · by_cases e : a' = a
      · subst e; left
        simp only [State.cmRmw, State.lastSet, State.len, View.join] at hk ⊢
        exact ⟨trivial, by omega⟩
      · right; refine ⟨a', ?_, ?_⟩
        · simpa [State.cmRmw, upd_apply, e, State.lastSet, State.len] using hk
        · show PcCovers ((upd s.pc a Pc.idle) a') w
          rw [other a' e]; exact hpc

/-- An agent that does not cover anything moving to a phase that covers
nothing, with its view growing within the history, keeps set bits published. -/
theorem pub_of_noncover {s s' : State} {a : Agent} {w b : Nat}
    (hh : s'.hist = s.hist) (hcm : s'.cm = s.cm) (hmsg : s'.msg = s.msg)
    (hpc : ∀ a', a' ≠ a → s'.pc a' = s.pc a') (hview : ∀ a', a' ≠ a → s'.view a' = s.view a')
    (hnot : ∀ w, ¬PcCovers (s.pc a) w) (hp : Published s w b) : Published s' w b := by
  have hls : s'.lastSet w b = s.lastSet w b := by simp [State.lastSet, State.len, hh]
  rcases hp with ⟨hc, hk⟩ | ⟨a', hk, hpc'⟩
  · left; rw [hcm, hmsg, hls]; exact ⟨hc, hk⟩
  · have e : a' ≠ a := by intro e; subst e; exact hnot w hpc'
    right; refine ⟨a', ?_, ?_⟩
    · rw [hls, hview a' e]; exact hk
    · rw [hpc a' e]; exact hpc'

theorem inv_check {c : Cfg} {s s' : State} {a : Agent} (inv : Inv c s)
    (h : step c s (.check a) = some s') : Inv c s' := by
  simp only [step] at h
  by_cases hg : ((s.pc a).isIdle && decide (0 < c.nw)) = true
  · simp only [hg, ↓reduceIte, Option.some.injEq] at h; subst h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hg
    obtain ⟨hidle, hnw⟩ := hg
    have hid : s.pc a = .idle := by cases hp : s.pc a <;> simp_all [Pc.isIdle]
    have other : ∀ b, b ≠ a → (upd s.pc a (Pc.check1 0 false)) b = s.pc b := fun b e => by simp [e]
    refine inv.noWrite rfl rfl (fun b w => inv.view_lt b w) inv.msg_lt (fun b k seen h => ?_)
      (fun b k seen h => ?_) (fun b h => ?_) (fun b w1 m1 m2 h => ?_)
      (fun w bt _ hp => pub_of_noncover (s := s) (a := a) rfl rfl rfl (fun a' e => other a' e)
        (fun _ _ => rfl) (by rw [hid]; simp [PcCovers]) hp)
    all_goals by_cases e : b = a
    all_goals first
      | (subst e; dsimp only at h; rw [upd_same] at h; cases h <;> omega)
      | (simp only [upd_apply, e, ↓reduceIte] at h; first
          | exact inv.check1_lt b k seen h | exact inv.check2_lt b k seen h
          | exact inv.clearing_nw b h | exact h)
  · simp only [hg] at h; cases h

theorem inv_clearMark {c : Cfg} {s s' : State} {a : Agent} (inv : Inv c s)
    (h : step c s (.clearMark a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i hpc
    simp only [Option.some.injEq] at h; subst h
    have hnw := inv.clearing_nw a hpc
    have other : ∀ b, b ≠ a → (upd s.pc a (Pc.check2 0 false)) b = s.pc b := fun b e => by simp [e]
    refine inv.noWrite rfl rfl (fun b w => ?_) (fun w => Nat.max_lt.2 ⟨inv.view_lt a w, inv.msg_lt w⟩)
      (fun b k seen h => ?_) (fun b k seen h => ?_) (fun b h => ?_) (fun b w1 m1 m2 h => ?_)
      (fun w bt hset hp => ?_)
    · simp only [State.cmRmw, upd_apply]
      split
      · exact Nat.max_lt.2 ⟨inv.view_lt _ w, inv.msg_lt w⟩
      · exact inv.view_lt b w
    all_goals try (by_cases e : b = a)
    all_goals first
      | (subst e; dsimp only at h; rw [upd_same] at h; cases h <;> omega)
      | (simp only [upd_apply, e, ↓reduceIte] at h; first
          | exact inv.check1_lt b k seen h | exact inv.check2_lt b k seen h
          | exact inv.clearing_nw b h | exact h)
      | skip
    -- The chunkmap bit goes clear; what it published, the checker now owes.
    rcases hp with ⟨_, hk⟩ | ⟨a', hk, hpc'⟩
    · right; refine ⟨a, ?_, ?_⟩
      · simp only [State.cmRmw, upd_apply, ↓reduceIte, View.join, State.lastSet, State.len] at hk ⊢
        omega
      · simp [PcCovers]
    · have e : a' ≠ a := by intro e; subst e; rw [hpc] at hpc'; exact hpc'
      right; refine ⟨a', ?_, ?_⟩
      · simpa [State.cmRmw, upd_apply, e, State.lastSet, State.len] using hk
      · show PcCovers ((upd s.pc a (Pc.check2 0 false)) a') w
        rw [other a' e]; exact hpc'
  · cases h

/-- What the empty check's read of word `k` does, when it succeeds. -/
theorem readWord_some {c : Cfg} {s s1 : State} {a k j : Nat} {seen seen' : Bool}
    (h : readWord c s a k j seen = some (s1, seen')) :
    k < c.nw ∧ s.view a k ≤ j ∧ j < s.len k ∧
    s1 = { s with view := upd s.view a (upd (s.view a) k j) } ∧
    seen' = (seen || Val.any c (s.at k j)) := by
  simp only [readWord] at h
  split at h
  · rename_i hg
    simp only [Option.some.injEq, Prod.mk.injEq] at h
    exact ⟨hg.1, hg.2.1, hg.2.2, h.1.symm, h.2.symm⟩
  · cases h

theorem inv_read {c : Cfg} {s s' : State} {a j : Nat} (inv : Inv c s)
    (h : step c s (.read a j) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i k seen hpc
    obtain ⟨⟨s1, seen'⟩, hrw, hmap⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨hk, _, hj, rfl, -⟩ := readWord_some hrw
    subst hmap; dsimp only
    have other : ∀ b, b ≠ a → (upd s.pc a (if k + 1 = c.nw then (if seen' then Pc.idle else .clearing)
        else .check1 (k + 1) seen')) b = s.pc b := fun b e => by simp [e]
    refine inv.noWrite rfl rfl (fun b w => ?_) inv.msg_lt (fun b k' sn h => ?_) (fun b k' sn h => ?_)
      (fun b h => ?_) (fun b w1 m1 m2 h => ?_)
      (fun w bt _ hp => pub_of_noncover (s := s) (a := a) rfl rfl rfl (fun a' e => other a' e)
        (fun a' e => by simp [e]) (by rw [hpc]; simp [PcCovers]) hp)
    · by_cases e : b = a
      · subst e; simp only [upd_same, upd_apply]; split
        · rename_i ew; subst ew; exact hj
        · exact inv.view_lt _ w
      · simp only [upd_apply, e, ↓reduceIte]; exact inv.view_lt b w
    all_goals by_cases e : b = a
    all_goals first
      | (subst e; dsimp only at h; rw [upd_same] at h
         split at h <;> (try split at h) <;> cases h <;> omega)
      | (simp only [upd_apply, e, ↓reduceIte] at h; first
          | exact inv.check1_lt b k' sn h | exact inv.check2_lt b k' sn h
          | exact inv.clearing_nw b h | exact h)
  · rename_i k seen hpc
    obtain ⟨⟨s1, seen'⟩, hrw, hmap⟩ := Option.map_eq_some_iff.1 h
    obtain ⟨hk, hvj, hj, rfl, hseen⟩ := readWord_some hrw
    subst hmap; dsimp only
    have other : ∀ b, b ≠ a → (upd s.pc a (if k + 1 = c.nw then (if seen' then Pc.recheck else .idle)
        else .check2 (k + 1) seen')) b = s.pc b := fun b e => by simp [e]
    refine inv.noWrite rfl rfl (fun b w => ?_) inv.msg_lt (fun b k' sn h => ?_) (fun b k' sn h => ?_)
      (fun b h => ?_) (fun b w1 m1 m2 h => ?_) (fun w bt hset hp => ?_)
    · by_cases e : b = a
      · subst e; simp only [upd_same, upd_apply]; split
        · rename_i ew; subst ew; exact hj
        · exact inv.view_lt _ w
      · simp only [upd_apply, e, ↓reduceIte]; exact inv.view_lt b w
    all_goals try (by_cases e : b = a)
    all_goals first
      | (subst e; dsimp only at h; rw [upd_same] at h
         split at h <;> (try split at h) <;> cases h <;> omega)
      | (simp only [upd_apply, e, ↓reduceIte] at h; first
          | exact inv.check1_lt b k' sn h | exact inv.check2_lt b k' sn h
          | exact inv.clearing_nw b h | exact h)
      | skip
    -- The re-read keeps covering every set bit it covered.
    rcases hp with ⟨hc, hkk⟩ | ⟨a', hkk, hpc'⟩
    · left; exact ⟨hc, hkk⟩
    · by_cases e : a' = a
      · subst e
        rw [hpc] at hpc'
        obtain ⟨hw, hb⟩ := inv.in_chunk w bt hset
        right; refine ⟨a', ?_, ?_⟩
        · show s.lastSet w bt ≤ upd s.view a' (upd (s.view a') k j) a' w
          simp only [upd_same, upd_apply]
          by_cases ew : w = k
          · subst ew; simp only [↓reduceIte]; omega
          · simp only [ew, ↓reduceIte]; exact hkk
        · show PcCovers ((upd s.pc a' _) a') w
          rw [upd_same]
          -- Reading word `w` itself finds the bit: the read is from its last set on.
          have hsaw : w = k → seen' = true := fun ew => by
            subst ew
            have hb' := at_set hset (inv.nonempty w) (Nat.le_trans hkk hvj) hj
            rw [hseen]
            simp only [Val.any, Bool.or_eq_true, List.any_eq_true, List.mem_range]
            exact .inr ⟨bt, hb, hb'⟩
          simp only [PcCovers] at hpc'
          split
          · rename_i hlast; split
            · trivial
            · rename_i hns
              exfalso
              rcases hpc' with hkw | hs
              · rcases Nat.lt_or_ge k w with hlt | hge
                · omega
                · exact hns (hsaw (by omega))
              · rw [hseen] at hns; simp [hs] at hns
          · simp only [PcCovers]
            rcases hpc' with hkw | hs
            · rcases Nat.lt_or_ge k w with hlt | hge
              · left; omega
              · right; exact hsaw (by omega)
            · right; rw [hseen]; simp [hs]
      · right; refine ⟨a', ?_, ?_⟩
        · show s.lastSet w bt ≤ upd s.view a (upd (s.view a) k j) a' w
          simpa [upd_apply, e] using hkk
        · show PcCovers ((upd s.pc a _) a') w
          rw [other a' e]; exact hpc'
  · cases h

/-! ## Steps that write a chunk word -/

/-- Agent `a` writes value `v'` to word `w0` (a read-modify-write), moves to
phase `p'`, and the holders become `own'`. -/
def wrote (s : State) (a w0 : Nat) (v' : Val) (p' : Pc) (own' : Nat → Nat → Option Agent) : State :=
  { s with hist := upd s.hist w0 (v' :: s.hist w0),
           view := upd s.view a (upd (s.view a) w0 (s.len w0)),
           pc := upd s.pc a p', owner := own' }

theorem wrote_val (s : State) (a w0 : Nat) (v' : Val) (p' : Pc) (own') (w : Nat) :
    (wrote s a w0 v' p' own').val w = if w = w0 then v' else s.val w := by
  by_cases e : w = w0 <;> simp [wrote, State.val, e]

/-- A write by an agent that owes nothing keeps `Inv`, given what it does to
newly set bits, to holders, and to its own phase. -/
theorem Inv.write {c : Cfg} {s : State} (inv : Inv c s) {a w0 : Nat} {v' : Val} {p' : Pc}
    {own' : Nat → Nat → Option Agent}
    (hnc : ∀ w, ¬PcCovers (s.pc a) w) (hw0 : w0 < c.nw)
    (hnew : ∀ b, v' b = true → s.val w0 b = false → PcCovers p' w0 ∧ b < c.bits)
    (hkeep : ∀ b, v' b = true → s.val w0 b = true → True)
    (hheld : ∀ w b x, own' w b = some x → (if w = w0 then v' else s.val w) b = false)
    (hp1 : ∀ k seen, p' ≠ .check1 k seen) (hp2 : ∀ k seen, p' ≠ .check2 k seen)
    (hp3 : p' ≠ .clearing)
    (hcl' : ∀ w1 m1 m2, p' = .claiming w1 m1 m2 → w1 + 1 < c.nw ∧
      (∀ b, m1 b = true → b < c.bits ∧ own' w1 b = some a) ∧ (∀ b, m2 b = true → b < c.bits))
    (hown : ∀ a' w1 m1 m2, a' ≠ a → s.pc a' = .claiming w1 m1 m2 →
      ∀ b, m1 b = true → own' w1 b = s.owner w1 b) :
    Inv c (wrote s a w0 v' p' own') := by
  have hval := wrote_val s a w0 v' p' own'
  have hlen : ∀ w, (wrote s a w0 v' p' own').len w = if w = w0 then s.len w0 + 1 else s.len w :=
    fun w => by by_cases e : w = w0 <;> simp [wrote, State.len, e]
  have hpcs : ∀ b, b ≠ a → (wrote s a w0 v' p' own').pc b = s.pc b := fun b e => by simp [wrote, e]
  have hviews : ∀ b, b ≠ a → (wrote s a w0 v' p' own').view b = s.view b := fun b e => by
    simp [wrote, e]
  refine ⟨fun w => ?_, fun b w => ?_, fun w => ?_, fun w b h => ?_, fun w b x h => ?_,
    fun b k seen h => ?_, fun b k seen h => ?_, fun b h => ?_, fun b w1 m1 m2 h => ?_,
    fun w b h => ?pub⟩
  case pub =>
    rw [hval] at h
    have hls_other : ∀ w, w ≠ w0 → (wrote s a w0 v' p' own').lastSet w b = s.lastSet w b :=
      fun w e => by simp [wrote, State.lastSet, State.len, e]
    have transfer : ∀ w, Published s w b → (wrote s a w0 v' p' own').lastSet w b = s.lastSet w b →
        Published (wrote s a w0 v' p' own') w b := fun w hp hls => by
      rcases hp with ⟨hc, hk⟩ | ⟨a', hk, hpc'⟩
      · left; rw [hls]; exact ⟨hc, hk⟩
      · have e : a' ≠ a := by intro e; subst e; exact hnc w hpc'
        right; refine ⟨a', ?_, ?_⟩
        · rw [hls, hviews a' e]; exact hk
        · rw [hpcs a' e]; exact hpc'
    by_cases e : w = w0
    · subst e
      simp only [↓reduceIte] at h
      cases hb : s.val w b
      · -- Newly set: last set by this write, which `a` has seen and owes.
        right; refine ⟨a, ?_, ?_⟩
        · show (wrote s a w v' p' own').lastSet w b ≤ (wrote s a w v' p' own').view a w
          simp only [State.lastSet, State.len, wrote, upd_same]
          rw [lastSet_cons_new h (by simpa [State.val] using hb)]
          simp
        · simp only [wrote, upd_same]; exact (hnew b h hb).1
      · apply transfer w (inv.published w b hb)
        simp only [State.lastSet, State.len, wrote, upd_same]
        exact lastSet_cons_keep h (by simpa [State.val] using hb)
    · simp only [e, ↓reduceIte] at h
      exact transfer w (inv.published w b h) (hls_other w e)
  · by_cases e : w = w0 <;> simp [wrote, e, inv.nonempty w]
  · rw [hlen]
    by_cases e : b = a
    · subst e; simp only [wrote, upd_same, upd_apply]
      by_cases ew : w = w0
      · subst ew; simp
      · simp only [ew, ↓reduceIte]; exact inv.view_lt b w
    · rw [hviews b e]; split
      · have := inv.view_lt b w0; rename_i ew; subst ew; omega
      · exact inv.view_lt b w
  · rw [hlen]; show s.msg w < _
    split
    · have := inv.msg_lt w0; rename_i ew; subst ew; omega
    · exact inv.msg_lt w
  · rw [hval] at h
    by_cases e : w = w0
    · subst e; simp only [↓reduceIte] at h
      cases hb : s.val w b
      · exact ⟨hw0, (hnew b h hb).2⟩
      · exact inv.in_chunk w b hb
    · simp only [e, ↓reduceIte] at h; exact inv.in_chunk w b h
  · rw [hval]; exact hheld w b x h
  all_goals try (by_cases e : b = a)
  all_goals first
    | (subst e; simp only [wrote, upd_same] at h; first
        | exact absurd h (hp1 _ _) | exact absurd h (hp2 _ _) | exact absurd h hp3
        | exact hcl' _ _ _ h)
    | (rw [hpcs b e] at h; first
        | exact inv.check1_lt b k seen h | exact inv.check2_lt b k seen h
        | exact inv.clearing_nw b h
        | (obtain ⟨h1, h2, h3⟩ := inv.claiming_ok b w1 m1 m2 h
           exact ⟨h1, fun bt hbt => ⟨(h2 bt hbt).1, by
             show own' w1 bt = some b; rw [hown b w1 m1 m2 e h bt hbt]; exact (h2 bt hbt).2⟩, h3⟩))
    | skip

theorem covers_get {c : Cfg} {v m : Val} {b : Nat} (h : Val.covers c v (Val.inChunk c m) = true)
    (hm : Val.inChunk c m b = true) : v b = true := by
  simp only [Val.covers, List.all_eq_true, List.mem_range] at h
  simp only [Val.inChunk, Bool.and_eq_true, decide_eq_true_eq] at hm
  have := h b hm.2
  simp [Val.inChunk, hm.1, hm.2] at this; exact this

theorem isIdle_eq {p : Pc} (h : p.isIdle = true) : p = .idle := by cases p <;> simp_all [Pc.isIdle]

theorem inv_free {c : Cfg} {s s' : State} {a w0 b0 : Nat} (inv : Inv c s)
    (h : step c s (.free a w0 b0) = some s') : Inv c s' := by
  simp only [step] at h
  by_cases hg : ((s.pc a).isIdle && s.owner w0 b0 == some a && decide (w0 < c.nw) &&
      decide (b0 < c.bits)) = true
  · simp only [hg, ↓reduceIte, Option.some.injEq] at h; subst h
    simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hg
    obtain ⟨⟨⟨hidle, hown⟩, hw0⟩, hb0⟩ := hg
    have hid := isIdle_eq hidle
    have hclr := inv.held_clear w0 b0 a hown
    show Inv c (wrote s a w0 (upd (s.val w0) b0 true) (.freeing w0 b0)
      (upd s.owner w0 (upd (s.owner w0) b0 none)))
    refine inv.write (by rw [hid]; simp [PcCovers]) hw0 (fun b hv hb => ?_) (fun _ _ _ => trivial)
      (fun w b x hx => ?_) (by simp) (by simp) (by simp) (by simp) (fun a' w1 m1 m2 e hpc b hm => ?_)
    · by_cases eb : b = b0
      · subst eb; exact ⟨trivial, hb0⟩
      · simp [eb, hb] at hv
    · by_cases ew : w = w0
      · subst ew; by_cases eb : b = b0
        · subst eb; simp at hx
        · simp only [upd_same, upd_apply, eb, ↓reduceIte] at hx ⊢
          exact inv.held_clear w b x hx
      · simp only [upd_apply, ew, ↓reduceIte] at hx ⊢; exact inv.held_clear w b x hx
    · by_cases ew : w1 = w0
      · subst ew; by_cases eb : b = b0
        · subst eb
          have := (inv.claiming_ok a' w1 m1 m2 hpc).2.1 b hm
          rw [hown] at this; exact absurd (Option.some.inj this.2) (Ne.symm e)
        · simp [eb]
      · simp [ew]
  · simp only [hg] at h; cases h

theorem inv_claim1 {c : Cfg} {s s' : State} {a w1 : Nat} {m1 m2 : Val} (inv : Inv c s)
    (h : step c s (.claim1 a w1 m1 m2) = some s') : Inv c s' := by
  simp only [step] at h
  by_cases hg : ((s.pc a).isIdle && decide (w1 + 1 < c.nw) &&
      Val.covers c (s.val w1) (Val.inChunk c m1)) = true
  · simp only [hg, ↓reduceIte, Option.some.injEq] at h; subst h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hg
    obtain ⟨⟨hidle, hw⟩, hcov⟩ := hg
    have hid := isIdle_eq hidle
    show Inv c (wrote s a w1 (fun b => s.val w1 b && !Val.inChunk c m1 b)
      (.claiming w1 (Val.inChunk c m1) (Val.inChunk c m2))
      (upd s.owner w1 (fun b => if Val.inChunk c m1 b then some a else s.owner w1 b)))
    refine inv.write (by rw [hid]; simp [PcCovers]) (by omega) (fun b hv hb => ?_)
      (fun _ _ _ => trivial) (fun w b x hx => ?_) (by simp) (by simp) (by simp)
      (fun w m m' hp => ?_) (fun a' w m m' e hpc b hm => ?_)
    · simp [hb] at hv
    · by_cases ew : w = w1
      · subst ew; simp only [upd_same, ↓reduceIte] at hx ⊢
        split at hx
        · rename_i hm; simp [hm]
        · rename_i hm; simp only [hm, Bool.not_false, Bool.and_true]
          exact inv.held_clear w b x hx
      · simp only [upd_apply, ew, ↓reduceIte] at hx ⊢; exact inv.held_clear w b x hx
    · simp only [Pc.claiming.injEq] at hp
      obtain ⟨rfl, rfl, rfl⟩ := hp
      refine ⟨hw, fun b hb => ⟨?_, by simp [hb]⟩, fun b hb => ?_⟩
      · simp only [Val.inChunk, Bool.and_eq_true, decide_eq_true_eq] at hb; exact hb.2
      · simp only [Val.inChunk, Bool.and_eq_true, decide_eq_true_eq] at hb; exact hb.2
    · by_cases ew : w = w1
      · subst ew
        by_cases hm1 : Val.inChunk c m1 b = true
        · have hset := covers_get hcov hm1
          have := (inv.claiming_ok a' w m m' hpc).2.1 b hm
          exact absurd hset (by rw [inv.held_clear w b a' this.2]; simp)
        · simp [hm1]
      · simp [ew]
  · simp only [hg] at h; cases h

theorem inv_claim2 {c : Cfg} {s s' : State} {a : Nat} (inv : Inv c s)
    (h : step c s (.claim2 a) = some s') : Inv c s' := by
  simp only [step] at h
  split at h
  · rename_i w1 m1 m2 hpc
    obtain ⟨hw, hm1, hm2⟩ := inv.claiming_ok a w1 m1 m2 hpc
    have hnc : ∀ w, ¬PcCovers (s.pc a) w := by rw [hpc]; simp [PcCovers]
    by_cases hcov : Val.covers c (s.val (w1 + 1)) m2 = true
    · simp only [hcov, ↓reduceIte, Option.some.injEq] at h; subst h
      have hget : ∀ b, m2 b = true → s.val (w1 + 1) b = true := fun b hb => by
        simp only [Val.covers, List.all_eq_true, List.mem_range] at hcov
        have := hcov b (hm2 b hb); simp [hb] at this; exact this
      show Inv c (wrote s a (w1 + 1) (fun b => s.val (w1 + 1) b && !m2 b) .idle
        (upd s.owner (w1 + 1) (fun b => if m2 b then some a else s.owner (w1 + 1) b)))
      refine inv.write hnc hw (fun b hv hb => ?_) (fun _ _ _ => trivial) (fun w b x hx => ?_)
        (by simp) (by simp) (by simp) (by simp) (fun a' w m m' e hpc' b hm => ?_)
      · simp [hb] at hv
      · by_cases ew : w = w1 + 1
        · subst ew; simp only [upd_same, ↓reduceIte] at hx ⊢
          split at hx
          · rename_i hm; simp [hm]
          · rename_i hm; simp only [hm, Bool.not_false, Bool.and_true]
            exact inv.held_clear _ b x hx
        · simp only [upd_apply, ew, ↓reduceIte] at hx ⊢; exact inv.held_clear w b x hx
      · by_cases ew : w = w1 + 1
        · subst ew
          by_cases hmb : m2 b = true
          · have := (inv.claiming_ok a' _ m m' hpc').2.1 b hm
            exact absurd (hget b hmb) (by rw [inv.held_clear _ b a' this.2]; simp)
          · simp [hmb]
        · simp [ew]
    · simp only [hcov, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h; subst h
      show Inv c (wrote s a w1 (fun b => s.val w1 b || m1 b) .remark
        (upd s.owner w1 (fun b => if m1 b then none else s.owner w1 b)))
      refine inv.write hnc (by omega) (fun b hv hb => ?_) (fun _ _ _ => trivial) (fun w b x hx => ?_)
        (by simp) (by simp) (by simp) (by simp) (fun a' w m m' e hpc' b hm => ?_)
      · simp only [hb, Bool.false_or] at hv
        exact ⟨trivial, (hm1 b hv).1⟩
      · by_cases ew : w = w1
        · subst ew; simp only [upd_same, ↓reduceIte] at hx ⊢
          split at hx
          · simp at hx
          · rename_i hm; simp only [hm, Bool.or_false]; exact inv.held_clear w b x hx
        · simp only [upd_apply, ew, ↓reduceIte] at hx ⊢; exact inv.held_clear w b x hx
      · by_cases ew : w = w1
        · subst ew
          by_cases hmb : m1 b = true
          · have h1 := (hm1 b hmb).2
            have h2 := ((inv.claiming_ok a' w m m' hpc').2.1 b hm).2
            rw [h1] at h2; exact absurd (Option.some.inj h2) (Ne.symm e)
          · simp [hmb]
        · simp [ew]
  · cases h

theorem step_inv {c : Cfg} {s s' : State} {a : Act} (inv : Inv c s) (h : step c s a = some s') :
    Inv c s' := by
  cases a with
  | free => exact inv_free inv h
  | claim1 => exact inv_claim1 inv h
  | claim2 => exact inv_claim2 inv h
  | check => exact inv_check inv h
  | read => exact inv_read inv h
  | clearMark => exact inv_clearMark inv h
  | freeMark a | restore a | remark a =>
    simp only [step] at h
    split at h
    · simp only [Option.some.injEq] at h; subst h
      exact inv.markSet a (fun w1 m1 m2 e => by simp_all)
    · cases h

/-! ## What the invariant gives -/

/-- The states a chunk can reach from `State.init c v0 owner` (whose held
bits are clear). -/
inductive Reachable (c : Cfg) (v0 : Nat → Val) (owner : Nat → Nat → Option Agent) : State → Prop
  | init : Reachable c v0 owner (State.init c v0 owner)
  | step {s s' : State} {a : Act} :
      Reachable c v0 owner s → step c s a = some s' → Reachable c v0 owner s'

theorem reachable_inv {c : Cfg} {v0 : Nat → Val} {owner : Nat → Nat → Option Agent}
    (hheld : ∀ w b a, owner w b = some a → v0 w b = false) {s : State}
    (h : Reachable c v0 owner s) : Inv c s := by
  induction h with
  | init => exact inv_init c v0 owner hheld
  | step _ hs ih => exact step_inv ih hs

/-- Every set bit is published: by the chunkmap word, or owed by an agent
mid-operation that has seen it. -/
theorem published {c : Cfg} {v0 owner} (hheld : ∀ w b a, owner w b = some a → v0 w b = false)
    {s : State} (h : Reachable c v0 owner s) {w b : Nat} (hset : s.val w b = true) :
    Published s w b :=
  (reachable_inv hheld h).published w b hset

/-- At rest, a chunk with a set bit has its chunkmap bit set: no set bit is
hidden from the searches. -/
theorem quiescent_marked {c : Cfg} {v0 owner} (hheld : ∀ w b a, owner w b = some a → v0 w b = false)
    {s : State} (h : Reachable c v0 owner s) (hrest : ∀ a, (s.pc a).isIdle = true)
    {w b : Nat} (hset : s.val w b = true) : s.cm = true := by
  rcases published hheld h hset with ⟨hc, _⟩ | ⟨a, _, hpc⟩
  · exact hc
  · rw [isIdle_eq (hrest a)] at hpc; exact absurd hpc (by simp [PcCovers])

/-- A claim takes only set bits, so never a bit someone holds: of a held bit,
every claim step leaves the holder alone. -/
theorem claim_takes_free {c : Cfg} {v0 owner} (hheld : ∀ w b a, owner w b = some a → v0 w b = false)
    {s s' : State} {a : Act} (h : Reachable c v0 owner s) (hs : step c s a = some s')
    {w b : Nat} {x : Agent} (hx : s.owner w b = some x) (hxa : x ≠ a.agent) :
    s'.owner w b = some x := by
  have inv := reachable_inv hheld h
  have hclr := inv.held_clear w b x hx
  cases a with
  | free ag w0 b0 =>
    simp only [step] at hs
    by_cases hg : ((s.pc ag).isIdle && s.owner w0 b0 == some ag && decide (w0 < c.nw) &&
        decide (b0 < c.bits)) = true
    · simp only [hg, ↓reduceIte, Option.some.injEq] at hs; subst hs
      simp only [Bool.and_eq_true, beq_iff_eq] at hg
      simp only [upd_apply]
      by_cases ew : w = w0
      · subst ew; by_cases eb : b = b0
        · subst eb; rw [hg.1.1.2] at hx; exact absurd (Option.some.inj hx).symm hxa
        · simp [eb, hx, State.rmw]
      · simp [ew, hx, State.rmw]
    · simp only [hg] at hs; cases hs
  | claim1 ag w1 m1 m2 =>
    simp only [step] at hs
    by_cases hg : ((s.pc ag).isIdle && decide (w1 + 1 < c.nw) &&
        Val.covers c (s.val w1) (Val.inChunk c m1)) = true
    · simp only [hg, ↓reduceIte, Option.some.injEq] at hs; subst hs
      simp only [Bool.and_eq_true] at hg
      simp only [upd_apply]
      by_cases ew : w = w1
      · subst ew; simp only [↓reduceIte]
        by_cases hm : Val.inChunk c m1 b = true
        · exact absurd (covers_get hg.2 hm) (by rw [hclr]; simp)
        · simp [hm, hx, State.rmw]
      · simp [ew, hx, State.rmw]
    · simp only [hg] at hs; cases hs
  | claim2 ag =>
    simp only [step] at hs
    split at hs
    · rename_i w1 m1 m2 hpc
      obtain ⟨_, hm1, hm2⟩ := inv.claiming_ok ag w1 m1 m2 hpc
      split at hs
      · rename_i hcov
        simp only [Option.some.injEq] at hs; subst hs
        simp only [upd_apply]
        by_cases ew : w = w1 + 1
        · subst ew; simp only [↓reduceIte]
          by_cases hm : m2 b = true
          · simp only [Val.covers, List.all_eq_true, List.mem_range] at hcov
            have := hcov b (hm2 b hm); simp [hm, hclr] at this
          · simp [hm, hx, State.rmw]
        · simp [ew, hx, State.rmw]
      · simp only [Option.some.injEq] at hs; subst hs
        simp only [upd_apply]
        by_cases ew : w = w1
        · subst ew; simp only [↓reduceIte]
          by_cases hm : m1 b = true
          · rw [(hm1 b hm).2] at hx; exact absurd (Option.some.inj hx).symm hxa
          · simp [hm, hx, State.rmw]
        · simp [ew, hx, State.rmw]
    · cases hs
  | read ag j =>
    simp only [step] at hs
    split at hs
    all_goals first
      | (cases hs; done)
      | (obtain ⟨⟨s1, sn⟩, hrw, hmap⟩ := Option.map_eq_some_iff.1 hs
         obtain ⟨-, -, -, rfl, -⟩ := readWord_some hrw
         subst hmap; exact hx)
  | _ =>
    simp only [step] at hs
    repeat' split at hs
    all_goals first
      | (cases hs; done)
      | (injection hs with hs; subst hs; simp [State.cmRmw, hx])

end Rimalloc.Model.Bitmap
