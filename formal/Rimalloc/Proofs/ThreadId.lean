import Rimalloc.Proofs.Linearize

/-!
# The thread-id word and the free decision

`mi_free` decides how to free a pointer from one *relaxed* load of the
page's thread-id word (`page->xthread_id`): if it names the calling thread
(and no flag is set) the block goes onto the page's local free list with
plain writes; otherwise it is pushed atomically onto `xthread_free`. The
word also carries two flags: abandoned-and-mapped, which tells an owner
reclaiming the page whether to clear its bit in the abandoned bitmap, and
has-interior-pointers, which tells `free` to round a pointer down to its
block.

The model keeps every value ever written to the word (`xhist`, in
modification order) and lets a relaxed load return any write the reader
does not already know to be overwritten (`XReadable`). Here we prove that
this is enough:

* **The local path is safe** (`free_local_owner`): a thread that reads its
  own id holds the page, and the page is in its theap. So `freeLocal`'s
  holder guard is implied by the C decision.
* **The holder reads exactly** (`holder_reads_exact`): every value the holder
  can read has the current owner (none) and the current mapped flag. A
  relaxed load is enough for the reclaim decision.
* **The interior flag is seen** (`interior_seen`): a thread holding an
  over-aligned pointer reads the flag set.

None of these needs the word to be accessed with release or acquire: the
writes the readers must see happen before the read through other
synchronization (the page's ownership hand-over, the program's hand-off of
the pointer).
-/

namespace Rimalloc.Model

/-- What holds of page `p`'s thread-id word. `W` marks extra witnesses that
an owner id is stale (in the heap layer: what a deleting thread has seen). -/
structure XPage (c : Cfg) (s : State) (W : Loc → Prop) (p : PageId) : Prop where
  unborn : s.born p = false → s.xhist p = []
  ownLt : s.born p = true → s.xown p < (s.xhist p).length
  /-- Writes after the owner's last one only set the interior flag. -/
  run : ∀ j, s.xown p ≤ j → j < (s.xhist p).length →
    (xat s p j).tid = (xat s p (s.xown p)).tid ∧ (xat s p j).mapped = (xat s p (s.xown p)).mapped
  /-- The owner's last write records the page's state. -/
  modeW : s.mode p ≠ .dead →
    (xat s p (s.xown p)).tid = (s.mode p).owner ∧ (xat s p (s.xown p)).mapped = (s.mode p).isMappedW
  /-- The holder has seen the owner's last write. -/
  ownX : ∀ t, s.holder p = some t → s.view t (.xw p (s.xown p)) = true
  /-- An unowned page's `xthread_free` message carries it. -/
  freeX : s.mode p ≠ .dead → s.holder p = none → s.msgTf p (.xw p (s.xown p)) = true
  /-- A thread named by an overwritten owner write knows a later write. -/
  stale : ∀ k t, k < s.xown p → (xat s p k).tid = some t →
    ∃ j, k < j ∧ j < (s.xhist p).length ∧ (s.view t (.xw p j) = true ∨ W (.xw p j))
  /-- A thread holding an over-aligned pointer has seen a write from which on
  the interior flag is set. -/
  interior : ∀ b u, s.user p b = some u → s.pending p b = false → 0 < s.uadj p b →
    ∃ i, i < (s.xhist p).length ∧ s.view u (.xw p i) = true ∧
      ∀ j, i ≤ j → j < (s.xhist p).length → (xat s p j).interior = true

end Rimalloc.Model

namespace Rimalloc.Proofs

open Rimalloc.Model

variable {c : Cfg} {ord : Orders} {s : State} {o : Out} {W W' : Loc → Prop}

theorem getD_append_lt {l : List XWord} {w d : XWord} {j : Nat} (h : j < l.length) :
    (l ++ [w]).getD j d = l.getD j d := by
  simp [List.getD_eq_getElem?_getD, List.getElem?_append_left h]

theorem getD_append_len {l : List XWord} {w d : XWord} : (l ++ [w]).getD l.length d = w := by
  simp [List.getD_eq_getElem?_getD]

theorem getLast_getD {l : List XWord} {d : XWord} :
    l.getLast?.getD d = l.getD (l.length - 1) d := by
  rcases List.eq_nil_or_concat l with rfl | ⟨l', w, rfl⟩
  · simp
  · simp [List.getD_eq_getElem?_getD]

/-- A step on another page leaves the page's word alone. -/
theorem XPage.frame {s s' : State} {q : PageId} (f : Frame s s' q) (hW : ∀ l, W l → W' l)
    (x : XPage c s W q) : XPage c s' W' q := by
  have xa : ∀ j, xat s' q j = xat s q j := by intro j; simp [xat, f.xhist]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [f.born, f.xhist]; exact x.unborn
  · rw [f.born, f.xown, f.xhist]; exact x.ownLt
  · intro j; rw [xa, xa, f.xown, f.xhist]; exact x.run j
  · rw [f.mode, xa, f.xown]; exact x.modeW
  · intro t ht; rw [f.xown]; rw [f.holder] at ht; exact f.view _ _ rfl (x.ownX t ht)
  · intro hd hn; rw [f.xown, f.msgTf _ rfl]; rw [f.mode] at hd; rw [f.holder] at hn
    exact x.freeX hd hn
  · intro k t hk hkt
    rw [f.xown] at hk; rw [xa] at hkt
    obtain ⟨j, h1, h2, h3⟩ := x.stale k t hk hkt
    refine ⟨j, h1, by rw [f.xhist]; exact h2, ?_⟩
    rcases h3 with h3 | h3
    · exact Or.inl (f.view _ _ rfl h3)
    · exact Or.inr (hW _ h3)
  · intro b u hu hp ha
    rw [f.user] at hu; rw [f.pending] at hp; rw [f.uadj] at ha
    obtain ⟨i, h1, h2, h3⟩ := x.interior b u hu hp ha
    refine ⟨i, by rw [f.xhist]; exact h1, f.view _ _ rfl h2, fun j hj hj' => ?_⟩
    rw [xa]; exact h3 j hj (by rw [f.xhist] at hj'; exact hj')

/-- A step that does not write page `p`'s word keeps its invariant, given how
it changes the page's owner, holder and users. -/
theorem XPage.nowrite {s s' : State} {p : PageId} (x : XPage c s W p) (hW : ∀ l, W l → W' l)
    (hxh : s'.xhist p = s.xhist p) (hxo : s'.xown p = s.xown p) (hb : s'.born p = s.born p)
    (hv : ∀ u j, s.view u (.xw p j) = true → s'.view u (.xw p j) = true)
    (hm : s'.mode p ≠ .dead → s.mode p ≠ .dead ∧ (s'.mode p).owner = (s.mode p).owner ∧
      (s'.mode p).isMappedW = (s.mode p).isMappedW)
    (hown : ∀ t, s'.holder p = some t → s'.view t (.xw p (s.xown p)) = true)
    (hfree : s'.mode p ≠ .dead → s'.holder p = none → s'.msgTf p (.xw p (s.xown p)) = true)
    (huser : ∀ b u, s'.user p b = some u → s'.pending p b = false → 0 < s'.uadj p b →
      s.user p b ≠ none ∧ s.pending p b = false ∧ s.uadj p b = s'.uadj p b)
    (huview : ∀ b u u', s'.user p b = some u → s.user p b = some u' → ∀ j,
      s.view u' (.xw p j) = true → s'.view u (.xw p j) = true) :
    XPage c s' W' p := by
  have xa : ∀ j, xat s' p j = xat s p j := by intro j; simp [xat, hxh]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [hb, hxh]; exact x.unborn
  · rw [hb, hxo, hxh]; exact x.ownLt
  · intro j; rw [xa, xa, hxo, hxh]; exact x.run j
  · intro hd
    obtain ⟨h1, h2, h3⟩ := hm hd
    rw [xa, hxo, h2, h3]; exact x.modeW h1
  · intro t ht; rw [hxo]; exact hown t ht
  · intro hd hn; rw [hxo]; exact hfree hd hn
  · intro k t hk hkt
    rw [hxo] at hk; rw [xa] at hkt
    obtain ⟨j, h1, h2, h3⟩ := x.stale k t hk hkt
    refine ⟨j, h1, by rw [hxh]; exact h2, ?_⟩
    rcases h3 with h3 | h3
    · exact Or.inl (hv _ _ h3)
    · exact Or.inr (hW _ h3)
  · intro b u hu hp ha
    obtain ⟨e1, e2, e3⟩ := huser b u hu hp ha
    obtain ⟨u', e1⟩ := Option.ne_none_iff_exists'.1 e1
    obtain ⟨i, h1, h2, h3⟩ := x.interior b u' e1 e2 (e3 ▸ ha)
    refine ⟨i, by rw [hxh]; exact h1, huview b u u' hu e1 _ h2, fun j hj hj' => ?_⟩
    rw [xa]; exact h3 j hj (by rw [hxh] at hj'; exact hj')

/-- A write to page `p`'s word appends `w`, seen by the writer `t` and nobody
else, and keeps every other view of the word. -/
structure Appends (s s' : State) (p : PageId) (t : Tid) (w : XWord) : Prop where
  xhist : s'.xhist p = s.xhist p ++ [w]
  born : s'.born p = true
  seen : s'.view t (.xw p (s.xhist p).length) = true
  view : ∀ u j, j < (s.xhist p).length → s.view u (.xw p j) = true → s'.view u (.xw p j) = true

/-- An owner write: the new value records the page's new state, and the
writer holds the page. -/
theorem XPage.ownerWrite {s s' : State} {p : PageId} {t : Tid} {w : XWord}
    (x : XPage c s W p) (hW : ∀ l, W l → W' l) (ap : Appends s s' p t w)
    (hxo : s'.xown p = (s.xhist p).length)
    (hm : s'.mode p ≠ .dead ∧ w.tid = (s'.mode p).owner ∧ w.mapped = (s'.mode p).isMappedW)
    (hh : s'.holder p = some t)
    (hstale : s.born p = true → ∀ t', (xat s p (s.xown p)).tid = some t' →
      t' = t ∨ W' (.xw p (s.xhist p).length))
    (hint : 0 < (s.xhist p).length → (xat s p ((s.xhist p).length - 1)).interior = true →
      w.interior = true)
    (huser : ∀ b u, s'.user p b = some u → s'.pending p b = false → 0 < s'.uadj p b →
      ∃ u', s.user p b = some u' ∧ s.pending p b = false ∧ s.uadj p b = s'.uadj p b ∧
        ∀ j, j < (s.xhist p).length → s.view u' (.xw p j) = true → s'.view u (.xw p j) = true) :
    XPage c s' W' p := by
  have xlt : ∀ j, j < (s.xhist p).length → xat s' p j = xat s p j := by
    intro j hj; simp only [xat, ap.xhist]; exact getD_append_lt hj
  have xn : xat s' p (s.xhist p).length = w := by simp [xat, ap.xhist]
  have len : (s'.xhist p).length = (s.xhist p).length + 1 := by simp [ap.xhist]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [ap.born]; intro h; cases h
  · intro _; rw [hxo, len]; omega
  · intro j h1 h2; rw [hxo] at h1; rw [len] at h2
    have : j = (s.xhist p).length := by omega
    subst this; rw [hxo]; exact ⟨rfl, rfl⟩
  · intro _; rw [hxo, xn]; exact ⟨hm.2.1, hm.2.2⟩
  · intro u hu; rw [hh] at hu; cases hu; rw [hxo]; exact ap.seen
  · intro _ hn; rw [hh] at hn; cases hn
  · intro k u hk hku
    rw [hxo] at hk; rw [xlt k hk] at hku
    by_cases ho : k < s.xown p
    · obtain ⟨j, h1, h2, h3⟩ := x.stale k u ho hku
      refine ⟨j, h1, by rw [len]; omega, ?_⟩
      rcases h3 with h3 | h3
      · exact Or.inl (ap.view _ _ h2 h3)
      · exact Or.inr (hW _ h3)
    · have hb : s.born p = true := by
        cases e : s.born p
        · rw [x.unborn e] at hk; simp at hk
        · rfl
      have := (x.run k (by omega) hk).1
      rw [this] at hku
      refine ⟨(s.xhist p).length, hk, by rw [len]; omega, ?_⟩
      rcases hstale hb u hku with rfl | h
      · exact Or.inl ap.seen
      · exact Or.inr h
  · intro b u hu hp ha
    obtain ⟨u', e1, e2, e3, e4⟩ := huser b u hu hp ha
    obtain ⟨i, h1, h2, h3⟩ := x.interior b u' e1 e2 (e3 ▸ ha)
    refine ⟨i, by rw [len]; omega, e4 _ h1 h2, fun j hj hj' => ?_⟩
    rw [len] at hj'
    by_cases e : j < (s.xhist p).length
    · rw [xlt j e]; exact h3 j hj e
    · have : j = (s.xhist p).length := by omega
      subst this; rw [xn]
      exact hint (by omega) (h3 _ (by omega) (by omega))

/-- A write that only changes the interior flag. -/
theorem XPage.flagWrite {s s' : State} {p : PageId} {t : Tid} {w : XWord}
    (x : XPage c s W p) (hW : ∀ l, W l → W' l) (ap : Appends s s' p t w)
    (hb : s.born p = true)
    (hxo : s'.xown p = s.xown p)
    (hw : w.tid = (xat s p ((s.xhist p).length - 1)).tid ∧
      w.mapped = (xat s p ((s.xhist p).length - 1)).mapped)
    (hmode : s'.mode p = s.mode p) (hhold : s'.holder p = s.holder p)
    (hmsg : s.msgTf p (.xw p (s.xown p)) = true → s'.msgTf p (.xw p (s.xown p)) = true)
    (huser : ∀ b u, s'.user p b = some u → s'.pending p b = false → 0 < s'.uadj p b →
      (u = t ∧ w.interior = true) ∨
      (w.interior = true ∧ ∃ u', s.user p b = some u' ∧ s.pending p b = false ∧
        s.uadj p b = s'.uadj p b ∧
        ∀ j, j < (s.xhist p).length → s.view u' (.xw p j) = true → s'.view u (.xw p j) = true)) :
    XPage c s' W' p := by
  have xlt : ∀ j, j < (s.xhist p).length → xat s' p j = xat s p j := by
    intro j hj; simp only [xat, ap.xhist]; exact getD_append_lt hj
  have xn : xat s' p (s.xhist p).length = w := by simp [xat, ap.xhist]
  have len : (s'.xhist p).length = (s.xhist p).length + 1 := by simp [ap.xhist]
  have olt := x.ownLt hb
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [ap.born]; intro h; cases h
  · intro _; rw [hxo, len]; omega
  · intro j h1 h2; rw [hxo] at h1 ⊢; rw [len] at h2
    rw [xlt _ olt]
    by_cases e : j < (s.xhist p).length
    · rw [xlt j e]; exact x.run j h1 e
    · have : j = (s.xhist p).length := by omega
      subst this; rw [xn, hw.1, hw.2]
      exact x.run _ (by omega) (by omega)
  · intro hd; rw [hxo, xlt _ olt, hmode]; rw [hmode] at hd; exact x.modeW hd
  · intro u hu; rw [hxo]; rw [hhold] at hu; exact ap.view _ _ olt (x.ownX u hu)
  · intro hd hn; rw [hxo]; rw [hmode] at hd; rw [hhold] at hn; exact hmsg (x.freeX hd hn)
  · intro k u hk hku
    rw [hxo] at hk; rw [xlt k (by omega)] at hku
    obtain ⟨j, h1, h2, h3⟩ := x.stale k u hk hku
    refine ⟨j, h1, by rw [len]; omega, ?_⟩
    rcases h3 with h3 | h3
    · exact Or.inl (ap.view _ _ h2 h3)
    · exact Or.inr (hW _ h3)
  · intro b u hu hp ha
    rcases huser b u hu hp ha with ⟨rfl, wi⟩ | ⟨wi, u', e1, e2, e3, e4⟩
    · refine ⟨(s.xhist p).length, by rw [len]; omega, ap.seen, fun j hj hj' => ?_⟩
      rw [len] at hj'
      have : j = (s.xhist p).length := by omega
      subst this; rw [xn]; exact wi
    · obtain ⟨i, h1, h2, h3⟩ := x.interior b u' e1 e2 (e3 ▸ ha)
      refine ⟨i, by rw [len]; omega, e4 _ h1 h2, fun j hj hj' => ?_⟩
      rw [len] at hj'
      by_cases e : j < (s.xhist p).length
      · rw [xlt j e]; exact h3 j hj e
      · have : j = (s.xhist p).length := by omega
        subst this; rw [xn]; exact wi

set_option hygiene false in
/-- Discharge `XPage.nowrite`'s conditions after a step. -/
macro "xnowrite" : tactic => `(tactic| (
  apply XPage.nowrite xp hW
  all_goals (try step_simp)
  all_goals (try intros)
  all_goals (try simp only [Mode.owner, Mode.isMappedW] at *)
  all_goals first
    | (simp_all; done)
    | ((repeat' split) <;> simp_all; done)
    | grind
    | ((repeat' split) <;> grind)))

set_option maxHeartbeats 4000000 in
/-- Steps that do not write the acting page's word keep its invariant. -/
theorem xpage_nowrite_steps (hs : Sufficient ord) (inv : Inv c s) (xi : ∀ p, XPage c s W p)
    (hW : ∀ l, W l → W' l) {a : Act} (h : step c ord s a = some o)
    (hnw : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) (hna : ∀ t p, a ≠ .abandon t p)
    (hnm : ∀ t p, a ≠ .map t p) (hnu : ∀ t p, a ≠ .unmap t p) (hnr : ∀ t p, a ≠ .reclaim t p)
    (hnmi : ∀ t p b, a ≠ .markInterior t p b) (hnci : ∀ t p, a ≠ .clearInterior t p) :
    XPage c o.s W' a.page := by
  have hl := step_live inv h hnw
  have hA1 : (ord .push).acq = true := hs.acq rfl
  have hA2 : (ord .claim).acq = true := hs.acq rfl
  have hR1 : (ord .unown).rel = true := hs.rel rfl
  have xp := xi a.page
  have pi := inv.page a.page
  have ownX := xp.ownX; have freeX := xp.freeX
  have theapHolder := pi.theapHolder; have claimer := pi.claimer
  have deadHolder := pi.deadHolder; have userAlloc := pi.userAlloc
  have pfree := pi.live
  simp only [Claiming] at claimer
  cases a with
  | init t p st n bs bo => exact absurd rfl (hnw t p st n bs bo)
  | abandon t p => exact absurd rfl (hna t p)
  | map t p => exact absurd rfl (hnm t p)
  | unmap t p => exact absurd rfl (hnu t p)
  | reclaim t p => exact absurd rfl (hnr t p)
  | markInterior t p b => exact absurd rfl (hnmi t p b)
  | clearInterior t p => exact absurd rfl (hnci t p)
  | alloc t p size align adj =>
    simp only [Act.page] at hl xp ownX freeX theapHolder claimer deadHolder userAlloc pfree ⊢
    simp only [step] at h
    split at h
    · rename_i b pg heq
      split at h
      · cases h
        obtain ⟨hb, rfl⟩ := Page.alloc_eq heq
        have hnu : s.user p b = none := by
          cases e : s.user p b with
          | none => rfl
          | some u =>
            exact absurd (userAlloc b u e).1 ((pfree hl).1.free_not_allocated hb)
        xnowrite
      · cases h
    · cases h
  | _ =>
    all_goals simp only [Act.page] at hl xp ownX freeX theapHolder claimer deadHolder userAlloc pfree ⊢
    all_goals simp only [step] at h
    all_goals (repeat' split at h)
    all_goals first
      | (cases h; done)
      | (cases h; xnowrite)

/-- The latest write records the page's state. -/
theorem XPage.latest {p : PageId} (x : XPage c s W p) (hb : s.born p = true)
    (hd : s.mode p ≠ .dead) :
    0 < (s.xhist p).length ∧
    (xat s p ((s.xhist p).length - 1)).tid = (s.mode p).owner ∧
    (xat s p ((s.xhist p).length - 1)).mapped = (s.mode p).isMappedW := by
  have h := x.ownLt hb
  obtain ⟨r1, r2⟩ := x.run ((s.xhist p).length - 1) (by omega) (by omega)
  obtain ⟨m1, m2⟩ := x.modeW hd
  exact ⟨by omega, r1.trans m1, r2.trans m2⟩

theorem xat_last {s : State} {p : PageId} :
    (s.xhist p).getLast?.getD XWord.default = xat s p ((s.xhist p).length - 1) := getLast_getD

set_option hygiene false in
/-- Discharge the conditions of a write lemma after a step. -/
macro "xwrite_tac" : tactic => `(tactic| (
  all_goals (try step_simp)
  all_goals (try simp only [xat_last, Mode.owner, Mode.isMappedW] at *)
  all_goals (try intros)
  all_goals first
    | (simp_all; done)
    | ((repeat' split) <;> simp_all; done)
    | grind
    | ((repeat' split) <;> grind)))

set_option maxHeartbeats 4000000 in
/-- Steps that write the acting page's word keep its invariant. -/
theorem xpage_own_page (hs : Sufficient ord) (inv : Inv c s) (xi : ∀ p, XPage c s W p)
    (hW : ∀ l, W l → W' l) {a : Act} (h : step c ord s a = some o) :
    XPage c o.s W' a.page := by
  have xp := xi a.page
  have pi := inv.page a.page
  have theapHolder := pi.theapHolder; have userAlloc := pi.userAlloc
  have geom := pi.geom; have pfree := pi.live
  cases a with
  | init t p st n bs bo =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨-, gb, -⟩ := g; cases h
      have h0 := xp.unborn gb
      apply XPage.ownerWrite (t := t) (w := ⟨some t, false, false⟩) xp hW
      · constructor <;> xwrite_tac
      all_goals xwrite_tac
    · cases h
  | abandon t p =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
      have hd : s.mode p ≠ .dead := by rw [gm]; simp
      have lt := XPage.latest xp (geom hd).1 hd
      have md := xp.modeW hd
      rw [gm] at lt md
      apply XPage.ownerWrite (t := t)
        (w := { xat s p ((s.xhist p).length - 1) with tid := none }) xp hW
      · constructor <;> xwrite_tac
      all_goals xwrite_tac
    · cases h
  | map t p =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
      have hd : s.mode p ≠ .dead := by rw [gm]; simp
      have lt := XPage.latest xp (geom hd).1 hd
      have md := xp.modeW hd
      rw [gm] at lt md
      apply XPage.ownerWrite (t := t)
        (w := { xat s p ((s.xhist p).length - 1) with mapped := true }) xp hW
      · constructor <;> xwrite_tac
      all_goals xwrite_tac
    · cases h
  | unmap t p =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gm, -⟩ := g; cases h
      have hd : s.mode p ≠ .dead := by rw [gm]; simp
      have lt := XPage.latest xp (geom hd).1 hd
      have md := xp.modeW hd
      rw [gm] at lt md
      apply XPage.ownerWrite (t := t)
        (w := { xat s p ((s.xhist p).length - 1) with mapped := false }) xp hW
      · constructor <;> xwrite_tac
      all_goals xwrite_tac
    · cases h
  | reclaim t p =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
      have hd : s.mode p ≠ .dead := by rcases gm with gm | gm <;> rw [gm] <;> simp
      have lt := XPage.latest xp (geom hd).1 hd
      have md := xp.modeW hd
      apply XPage.ownerWrite (t := t)
        (w := { xat s p ((s.xhist p).length - 1) with tid := some t, mapped := false }) xp hW
      · constructor <;> xwrite_tac
      all_goals (rcases gm with gm | gm <;> rw [gm] at lt md <;> xwrite_tac)
    · cases h
  | markInterior t p b =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gu, gp⟩ := g; cases h
      have hd := (userAlloc b t gu).2.1
      have hb := (geom hd).1
      have lt := XPage.latest xp hb hd
      have olt := xp.ownLt hb
      apply XPage.flagWrite (t := t)
        (w := { xat s p ((s.xhist p).length - 1) with interior := true }) xp hW
      · constructor <;> xwrite_tac
      all_goals xwrite_tac
    · cases h
  | clearInterior t p =>
    simp only [Act.page] at *
    simp only [step] at h
    split at h
    · rename_i g; obtain ⟨gh, gu⟩ := g; cases h
      have hd : s.mode p ≠ .dead := fun e => by rw [pi.deadHolder e] at gh; cases gh
      have hb := (geom hd).1
      have lt := XPage.latest xp hb hd
      have olt := xp.ownLt hb
      have nouser : ∀ b u, s.user p b ≠ some u := by
        intro b u e
        have := (userAlloc b u e).1
        rw [((pfree hd).1.used_zero gu).1] at this; cases this
      apply XPage.flagWrite (t := t)
        (w := { xat s p ((s.xhist p).length - 1) with interior := false }) xp hW
      · constructor <;> xwrite_tac
      all_goals xwrite_tac
    · cases h
  | _ =>
    all_goals
      exact xpage_nowrite_steps hs inv xi hW h (fun _ _ _ _ _ _ e => by cases e)
        (fun _ _ e => by cases e) (fun _ _ e => by cases e) (fun _ _ e => by cases e)
        (fun _ _ e => by cases e) (fun _ _ _ e => by cases e) (fun _ _ e => by cases e)

set_option maxHeartbeats 4000000 in
/-- A step only appends to the words' histories, and every thread keeps
having seen the writes it had seen. -/
theorem step_xmono {a : Act} (h : step c ord s a = some o) :
    (∀ p, (s.xhist p).length ≤ (o.s.xhist p).length) ∧
    ∀ u p j, j < (s.xhist p).length → s.view u (.xw p j) = true → o.s.view u (.xw p j) = true := by
  cases a <;> simp only [step] at h <;> (repeat' split at h) <;>
    first
      | (cases h; done)
      | (cases h
         refine ⟨fun q => ?_, fun u q j hj hv => ?_⟩ <;> step_simp <;>
           first
             | (simp_all; done)
             | ((repeat' split) <;> simp_all <;> omega)
             | grind)

/-- **Every step keeps the thread-id word's invariant**, for any witnesses
`W` that the step keeps. -/
theorem xpage_step (hs : Sufficient ord) (inv : Inv c s) (xi : ∀ p, XPage c s W p)
    (hW : ∀ l, W l → W' l) {a : Act} (h : step c ord s a = some o) (p : PageId) :
    XPage c o.s W' p := by
  by_cases e : p = a.page
  · subst e; exact xpage_own_page hs inv xi hW h
  · exact XPage.frame (step_frame h e) hW (xi p)

theorem xpage_init (c : Cfg) (W : Loc → Prop) (p : PageId) : XPage c State.init W p := by
  constructor <;> intros <;> simp_all [State.init]

/-- In every reachable state the thread-id words satisfy their invariant
(with no extra witnesses). -/
theorem reachable_xpage (hs : Sufficient ord) {s : State} (hr : Reachable c ord s) (p : PageId) :
    XPage c s (fun _ => False) p := by
  induction hr generalizing p with
  | init => exact xpage_init c _ p
  | step hr h ih =>
    exact xpage_step hs (reachable_inv hs hr) ih (fun _ e => e) h p

/-! ## What a relaxed load of the word may decide -/

theorem Mode.owner_eq_some {m : Mode} {t : Tid} : m.owner = some t ↔ m = .theap t := by
  cases m <;> simp [Mode.owner]

/-- The local free path is safe: a thread that reads its own id in the word
of a live page holds the page, in its theap. -/
theorem free_local_owner_of {p : PageId} {t : Tid} {k : Nat} (x : XPage c s W p)
    (pi : PageInv c s p) (hW : ∀ l, ¬W l) (hd : s.mode p ≠ .dead) (hr : XReadable s t p k)
    (ht : (xat s p k).tid = some t) : s.holder p = some t ∧ s.mode p = .theap t := by
  have hb := (pi.geom hd).1
  by_cases hk : k < s.xown p
  · obtain ⟨j, h1, h2, h3⟩ := x.stale k t hk ht
    rcases h3 with h3 | h3
    · have := hr.2 j h2 h3; omega
    · exact absurd h3 (hW _)
  · have := (x.run k (by omega) hr.1).1
    rw [this, (x.modeW hd).1, Mode.owner_eq_some] at ht
    exact ⟨pi.theapHolder t ht, ht⟩

/-- The holder's relaxed load returns the page's current owner and mapped
flag. -/
theorem holder_reads_exact_of {p : PageId} {t : Tid} {k : Nat} (x : XPage c s W p)
    (pi : PageInv c s p) (hh : s.holder p = some t) (hr : XReadable s t p k) :
    (xat s p k).tid = (s.mode p).owner ∧ (xat s p k).mapped = (s.mode p).isMappedW := by
  have hd : s.mode p ≠ .dead := fun e => by rw [pi.deadHolder e] at hh; cases hh
  have hb := (pi.geom hd).1
  have olt := x.ownLt hb
  have hk := hr.2 _ olt (x.ownX t hh)
  obtain ⟨r1, r2⟩ := x.run k hk hr.1
  obtain ⟨m1, m2⟩ := x.modeW hd
  exact ⟨r1.trans m1, r2.trans m2⟩

/-- A thread holding an over-aligned pointer reads the interior flag set. -/
theorem interior_seen_of {p : PageId} {b : Nat} {u : Tid} {k : Nat} (x : XPage c s W p)
    (hu : s.user p b = some u) (hp : s.pending p b = false) (ha : 0 < s.uadj p b)
    (hr : XReadable s u p k) : (xat s p k).interior = true := by
  obtain ⟨i, h1, h2, h3⟩ := x.interior b u hu hp ha
  exact h3 k (hr.2 i h1 h2) hr.1

/-! ## From a pointer back to its block -/

/-- Where page `p`'s first block starts (`mi_page_start`). -/
def pageStart (c : Cfg) (s : State) (p : PageId) : Nat := (s.area p).1 * c.sliceSize + s.boff p

/-- `_mi_page_ptr_unalign` if the interior flag is set, else the pointer. -/
def unalign (c : Cfg) (s : State) (p : PageId) (a : Nat) (interior : Bool) : Nat :=
  if interior then a - (a - pageStart c s p) % s.bsize p else a

/-- **A freed pointer resolves to its block.** For a pointer the program
holds, the page map names its page, and the free path, rounding down when it
reads the interior flag, finds the start of its block. -/
theorem free_resolves_of {p : PageId} {b : Nat} {u : Tid} {k : Nat} (inv : Inv c s)
    (x : XPage c s W p) (hu : s.user p b = some u) (hp : s.pending p b = false)
    (hr : XReadable s u p k) :
    s.pmap ((userAt c s p b).addr / c.sliceSize) = some p ∧
    unalign c s p (userAt c s p b).addr (xat s p k).interior = (blockAt c s p b).addr := by
  obtain ⟨hb, hd, -⟩ := (inv.page p).userAlloc b u hu
  obtain ⟨hlt, hin⟩ := (inv.page p).adjIn b hb
  refine ⟨?_, ?_⟩
  · have zpos : 0 < c.sliceSize := by
      apply Nat.pos_of_ne_zero; intro z; simp [z] at hin
    apply ((inv.slice _).reg p).2
    refine ⟨hd, ?_⟩
    simp only [sliceRange, List.mem_range', userAt, blockAt]
    refine ⟨(s.boff p + b * s.bsize p + s.uadj p b) / c.sliceSize, ?_, ?_⟩
    · exact (Nat.div_lt_iff_lt_mul zpos).2 hin
    · rw [show (s.area p).1 * c.sliceSize + s.boff p + b * s.bsize p + s.uadj p b =
          (s.boff p + b * s.bsize p + s.uadj p b) + c.sliceSize * (s.area p).1 by
          rw [Nat.mul_comm]; omega]
      rw [Nat.add_mul_div_left _ _ zpos]; omega
  · unfold unalign
    split
    · have e : (userAt c s p b).addr - pageStart c s p = s.uadj p b + s.bsize p * b := by
        simp only [userAt, blockAt, pageStart]; rw [Nat.mul_comm (s.bsize p) b]; omega
      rw [e, Nat.add_mul_mod_self_left, Nat.mod_eq_of_lt hlt]
      simp only [userAt]; omega
    · rename_i hi
      have : s.uadj p b = 0 := by
        apply Classical.byContradiction; intro hz
        exact hi (interior_seen_of x hu hp (Nat.pos_of_ne_zero hz) hr)
      simp [userAt, this]

/-! ## In every reachable state -/

theorem free_local_owner (hs : Sufficient ord) (hr : Reachable c ord s) {p : PageId} {b : Nat}
    {t : Tid} {k : Nat} (hu : s.user p b = some t) (hrd : XReadable s t p k)
    (ht : (xat s p k).tid = some t) : s.holder p = some t ∧ s.mode p = .theap t :=
  free_local_owner_of (reachable_xpage hs hr p) ((reachable_inv hs hr).page p) (fun _ h => h)
    ((((reachable_inv hs hr).page p).userAlloc b t hu).2.1) hrd ht

theorem holder_reads_exact (hs : Sufficient ord) (hr : Reachable c ord s) {p : PageId}
    {t : Tid} {k : Nat} (hh : s.holder p = some t) (hrd : XReadable s t p k) :
    (xat s p k).tid = (s.mode p).owner ∧ (xat s p k).mapped = (s.mode p).isMappedW :=
  holder_reads_exact_of (reachable_xpage hs hr p) ((reachable_inv hs hr).page p) hh hrd

theorem free_resolves (hs : Sufficient ord) (hr : Reachable c ord s) {p : PageId} {b : Nat}
    {u : Tid} {k : Nat} (hu : s.user p b = some u) (hp : s.pending p b = false)
    (hrd : XReadable s u p k) :
    s.pmap ((userAt c s p b).addr / c.sliceSize) = some p ∧
    unalign c s p (userAt c s p b).addr (xat s p k).interior = (blockAt c s p b).addr :=
  free_resolves_of (reachable_inv hs hr) (reachable_xpage hs hr p) hu hp hrd

end Rimalloc.Proofs
