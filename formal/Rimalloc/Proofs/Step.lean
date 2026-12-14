import Rimalloc.Model.Invariant

/-!
# What each piece of a step does

Simp lemmas for `upd`, `Out.touch`, `Out.check` and the atomic
read-modify-writes, and the frame lemma: a step that only changes page `p`
keeps the invariant of every other page.
-/

namespace Rimalloc.Model

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (v : β) :
    upd f a v a = v := by simp [upd]

@[simp] theorem upd_ne {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (v : β) (h : x ≠ a) :
    upd f a v x = f x := by simp [upd, h]

theorem ite_app {α β : Type} {c : Prop} [Decidable c] (f g : α → β) (x : α) :
    (if c then f else g) x = if c then f x else g x := by
  split <;> rfl

theorem upd_apply {α β : Type} [DecidableEq α] (f : α → β) (a : α) (v : β) (x : α) :
    upd f a v x = if x = a then v else f x := rfl

@[simp] theorem View.join_apply (v w : View) (l : Loc) : v.join w l = (v l || w l) := rfl

namespace Out

variable (o : Out) (t : Tid) (l : Loc)

@[simp] theorem touch_race : (o.touch t l).race = (o.race || !o.s.view t l) := rfl
@[simp] theorem touch_view (u : Tid) (k : Loc) :
    (o.touch t l).s.view u k = if k = l then decide (u = t) else o.s.view u k := rfl
@[simp] theorem touch_msgTf (p : PageId) (k : Loc) :
    (o.touch t l).s.msgTf p k = if k = l then false else o.s.msgTf p k := rfl
@[simp] theorem touch_msgBit (p : PageId) (k : Loc) :
    (o.touch t l).s.msgBit p k = if k = l then false else o.s.msgBit p k := rfl
@[simp] theorem touch_msgSlice (p : PageId) (k : Loc) :
    (o.touch t l).s.msgSlice p k = if k = l then false else o.s.msgSlice p k := rfl
@[simp] theorem touch_page : (o.touch t l).s.page = o.s.page := rfl
@[simp] theorem touch_mode : (o.touch t l).s.mode = o.s.mode := rfl
@[simp] theorem touch_holder : (o.touch t l).s.holder = o.s.holder := rfl
@[simp] theorem touch_bit : (o.touch t l).s.bit = o.s.bit := rfl
@[simp] theorem touch_pc : (o.touch t l).s.pc = o.s.pc := rfl
@[simp] theorem touch_anchor : (o.touch t l).s.anchor = o.s.anchor := rfl
@[simp] theorem touch_user : (o.touch t l).s.user = o.s.user := rfl

@[simp] theorem check_s : (o.check t l).s = o.s := rfl
@[simp] theorem check_race : (o.check t l).race = (o.race || !o.s.view t l) := rfl

@[simp] theorem map_s (f : State → State) : (o.map f).s = f o.s := rfl
@[simp] theorem map_race (f : State → State) : (o.map f).race = o.race := rfl

theorem touchAll_cons (ls : List Loc) :
    o.touchAll t (l :: ls) = (o.touch t l).touchAll t ls := rfl

@[simp] theorem touchAll_nil : o.touchAll t [] = o := rfl

/-- `touchAll` on a list, component by component. -/
theorem touchAll_spec (ls : List Loc) :
    (∀ u k, (o.touchAll t ls).s.view u k = if k ∈ ls then decide (u = t) else o.s.view u k) ∧
    (∀ p k, (o.touchAll t ls).s.msgTf p k = if k ∈ ls then false else o.s.msgTf p k) ∧
    (∀ p k, (o.touchAll t ls).s.msgBit p k = if k ∈ ls then false else o.s.msgBit p k) ∧
    (∀ p k, (o.touchAll t ls).s.msgSlice p k = if k ∈ ls then false else o.s.msgSlice p k) ∧
    (o.touchAll t ls).s.page = o.s.page ∧ (o.touchAll t ls).s.mode = o.s.mode ∧
    (o.touchAll t ls).s.holder = o.s.holder ∧ (o.touchAll t ls).s.bit = o.s.bit ∧
    (o.touchAll t ls).s.pc = o.s.pc ∧ (o.touchAll t ls).s.anchor = o.s.anchor ∧
    (o.touchAll t ls).s.user = o.s.user ∧
    (o.touchAll t ls).race = (o.race || ls.any fun l => !o.s.view t l) := by
  induction ls generalizing o with
  | nil => simp
  | cons l ls ih =>
    obtain ⟨hv, hm1, hm2, hm3, hp, hmo, hh, hb, hpc, ha, hu, hr⟩ := ih (o.touch t l)
    rw [touchAll_cons]
    refine ⟨fun u k => ?_, fun p k => ?_, fun p k => ?_, fun p k => ?_, by simp [hp],
      by simp [hmo], by simp [hh], by simp [hb], by simp [hpc], by simp [ha], by simp [hu], ?_⟩
    · rw [hv]; by_cases e : k = l <;> simp [e]
    · rw [hm1]; by_cases e : k = l <;> simp [e]
    · rw [hm2]; by_cases e : k = l <;> simp [e]
    · rw [hm3]; by_cases e : k = l <;> simp [e]
    · rw [hr]
      cases hl : o.s.view t l
      · simp [hl]
      · have : ∀ k, (if k = l then true else o.s.view t k) = o.s.view t k := by
          intro k; by_cases e : k = l <;> simp [e, hl]
        simp [hl, this]

variable (ls : List Loc)

@[simp] theorem touchAll_view (u : Tid) (k : Loc) :
    (o.touchAll t ls).s.view u k = if k ∈ ls then decide (u = t) else o.s.view u k :=
  (o.touchAll_spec t ls).1 u k
@[simp] theorem touchAll_msgTf (p : PageId) (k : Loc) :
    (o.touchAll t ls).s.msgTf p k = if k ∈ ls then false else o.s.msgTf p k :=
  (o.touchAll_spec t ls).2.1 p k
@[simp] theorem touchAll_msgBit (p : PageId) (k : Loc) :
    (o.touchAll t ls).s.msgBit p k = if k ∈ ls then false else o.s.msgBit p k :=
  (o.touchAll_spec t ls).2.2.1 p k
@[simp] theorem touchAll_msgSlice (p : PageId) (k : Loc) :
    (o.touchAll t ls).s.msgSlice p k = if k ∈ ls then false else o.s.msgSlice p k :=
  (o.touchAll_spec t ls).2.2.2.1 p k
@[simp] theorem touchAll_page : (o.touchAll t ls).s.page = o.s.page :=
  (o.touchAll_spec t ls).2.2.2.2.1
@[simp] theorem touchAll_mode : (o.touchAll t ls).s.mode = o.s.mode :=
  (o.touchAll_spec t ls).2.2.2.2.2.1
@[simp] theorem touchAll_holder : (o.touchAll t ls).s.holder = o.s.holder :=
  (o.touchAll_spec t ls).2.2.2.2.2.2.1
@[simp] theorem touchAll_bit : (o.touchAll t ls).s.bit = o.s.bit :=
  (o.touchAll_spec t ls).2.2.2.2.2.2.2.1
@[simp] theorem touchAll_pc : (o.touchAll t ls).s.pc = o.s.pc :=
  (o.touchAll_spec t ls).2.2.2.2.2.2.2.2.1
@[simp] theorem touchAll_anchor : (o.touchAll t ls).s.anchor = o.s.anchor :=
  (o.touchAll_spec t ls).2.2.2.2.2.2.2.2.2.1
@[simp] theorem touchAll_user : (o.touchAll t ls).s.user = o.s.user :=
  (o.touchAll_spec t ls).2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem touchAll_race :
    (o.touchAll t ls).race = (o.race || ls.any fun l => !o.s.view t l) :=
  (o.touchAll_spec t ls).2.2.2.2.2.2.2.2.2.2.2

theorem checkAll_spec :
    (o.checkAll t ls).s = o.s ∧
    (o.checkAll t ls).race = (o.race || ls.any fun l => !o.s.view t l) := by
  induction ls generalizing o with
  | nil => simp [checkAll]
  | cons l ls ih =>
    obtain ⟨hs, hr⟩ := ih (o.check t l)
    refine ⟨by simp [checkAll, List.foldl_cons] at hs ⊢; exact hs, ?_⟩
    show ((o.check t l).checkAll t ls).race = _
    rw [hr]; simp [Bool.or_assoc]

@[simp] theorem checkAll_s : (o.checkAll t ls).s = o.s := (o.checkAll_spec t ls).1
@[simp] theorem checkAll_race :
    (o.checkAll t ls).race = (o.race || ls.any fun l => !o.s.view t l) :=
  (o.checkAll_spec t ls).2

end Out

/-! ## The frame lemma -/

/-- A step leaves page `q` alone: everything about `q` is unchanged, except
that threads may have seen more of `q`'s locations. -/
structure Frame (s s' : State) (q : PageId) : Prop where
  page : s'.page q = s.page q
  mode : s'.mode q = s.mode q
  holder : s'.holder q = s.holder q
  bit : s'.bit q = s.bit q
  user : s'.user q = s.user q
  anchor : ∀ t, s'.anchor t q = s.anchor t q
  claiming : ∀ t, s'.pc t = .claiming q ↔ s.pc t = .claiming q
  rearm : ∀ t, s'.pc t = .rearm q ↔ s.pc t = .rearm q
  msgTf : ∀ l, l.page = q → s'.msgTf q l = s.msgTf q l
  msgBit : ∀ l, l.page = q → s'.msgBit q l = s.msgBit q l
  born : s'.born q = s.born q
  area : s'.area q = s.area q
  bsize : s'.bsize q = s.bsize q
  prior : s'.prior q = s.prior q
  msgSlice : ∀ j l, l.page = q → s.msgSlice j l = true → s'.msgSlice j l = true
  view : ∀ t l, l.page = q → s.view t l = true → s'.view t l = true

theorem Frame.claimingP {s s' : State} {q : PageId} (f : Frame s s' q) (t : Tid) :
    Claiming s' t q ↔ Claiming s t q := by
  simp [Claiming, f.claiming t, f.rearm t]

theorem mem_pageLocs {c : Cfg} {p : PageId} {l : Loc} (h : l ∈ pageLocs c p ++ accLocs c p) :
    l.page = p := by
  simp [pageLocs, accLocs] at h
  rcases h with rfl | rfl | ⟨i, _, rfl⟩ | ⟨t, _, rfl⟩ <;> rfl

theorem Frame.pageInv {c : Cfg} {s s' : State} {q : PageId} (f : Frame s s' q)
    (h : PageInv c s q) : PageInv c s' q := by
  have cl := f.claimingP
  have bitcov : ∀ u, BitCov c s q u → BitCov c s' q u := by
    rintro u (⟨hm, hb⟩ | ⟨w, hw, hc, hv⟩)
    · exact Or.inl ⟨f.mode ▸ hm, (f.msgBit _ rfl).trans hb⟩
    · exact Or.inr ⟨w, hw, (cl w).2 hc, f.view _ _ rfl hv⟩
  constructor <;> (try simp only [f.page, f.mode, f.holder, f.bit, f.user])
  · exact h.live
  · exact h.deadHolder
  · exact h.bitMapped
  · exact h.theapHolder
  · exact h.claimedHolder
  · exact h.holderLt
  · intro t ht; exact h.claimer t ((cl t).1 ht)
  · intro t u ht hu; exact h.claimerUnique t u ((cl t).1 ht) ((cl u).1 hu)
  · intro hm hb
    obtain ⟨t, ht⟩ := h.waitEnds hm hb
    exact ⟨t, (cl t).2 ht⟩
  · exact h.userAlloc
  · exact h.allocUser
  · exact h.notStranded
  · intro t b hb; rw [f.anchor] at hb; exact h.anchor t b hb
  · intro t b hb; rw [f.anchor] at hb; exact h.anchorMode t b hb
  · intro t ht
    have := h.ownFields t ht
    exact ⟨f.view _ _ rfl this.1, f.view _ _ rfl this.2⟩
  · intro t ht b hb ha htf; exact f.view _ _ rfl (h.ownBlocks t ht b hb ha htf)
  · intro t ht b hb
    rcases h.tfBlocks t ht b hb with e | e
    · exact Or.inl ((f.msgTf _ rfl).trans e)
    · exact Or.inr (f.view _ _ rfl e)
  · intro hd hn
    have := h.freeFields hd hn
    exact ⟨(f.msgTf _ rfl).trans this.1, (f.msgTf _ rfl).trans this.2⟩
  · intro hd hn b hb ha; exact (f.msgTf _ rfl).trans (h.freeBlocks hd hn b hb ha)
  · intro t b hb
    rw [f.anchor] at hb
    have := h.anchorBlocks t b hb
    exact ⟨f.view _ _ rfl this.1, fun x hx => f.view _ _ rfl (this.2 x hx)⟩
  · intro b t hb
    have := h.userView b t hb
    exact ⟨f.view _ _ rfl this.1, f.view _ _ rfl this.2⟩
  · intro t ht; exact f.view _ _ rfl (h.claimerHdr t ((cl t).1 ht))
  · intro t ht u hu hm
    rw [f.msgBit _ rfl] at hm
    exact f.view _ _ rfl (h.claimerBit t ((f.claiming t).1 ht) u hu hm)
  · intro hb; exact (f.msgBit _ rfl).trans (h.bitHdr hb)
  · intro t ht u hu
    rcases h.accHeld t ht u hu with e | ⟨e, ne⟩ | e
    · exact Or.inl (f.view _ _ rfl e)
    · exact Or.inr (Or.inl ⟨(f.msgTf _ rfl).trans e, ne⟩)
    · exact Or.inr (Or.inr (bitcov u e))
  · intro hd hn u hu
    rcases h.accFree hd hn u hu with e | e
    · exact Or.inl ((f.msgTf _ rfl).trans e)
    · exact Or.inr (bitcov u e)
  · intro hb
    rw [f.born] at hb
    obtain ⟨h1, h2, h3⟩ := h.unborn hb
    exact ⟨h1, f.prior ▸ h2, fun t l hl => f.view _ _ (mem_pageLocs hl) (h3 t l hl)⟩
  · intro hd
    rw [f.born, f.bsize, f.area]
    exact h.geom hd


/-! ## Atomic read-modify-writes -/

namespace Out

variable (o : Out) (ord : Ord) (t : Tid) (p : PageId)

/-- The view after an acquire on a message `m`. -/
def acqView (s : State) (ord : Ord) (t : Tid) (m : View) : Tid → View :=
  fun u k => if ord.acq = true ∧ u = t then s.view t k || m k else s.view u k

theorem rmwTf_spec :
    (∀ u k, (o.rmwTf ord t p).s.view u k =
      if k = .acc t p then decide (u = t) else acqView o.s ord t (o.s.msgTf p) u k) ∧
    (∀ q k, (o.rmwTf ord t p).s.msgTf q k =
      if ord.rel = true ∧ q = p then
        ((if k = .acc t p then false else o.s.msgTf p k) ||
         (if k = .acc t p then true else acqView o.s ord t (o.s.msgTf p) t k))
      else if k = .acc t p then false else o.s.msgTf q k) ∧
    (∀ q k, (o.rmwTf ord t p).s.msgBit q k = if k = .acc t p then false else o.s.msgBit q k) ∧
    (∀ q k, (o.rmwTf ord t p).s.msgSlice q k = if k = .acc t p then false else o.s.msgSlice q k) ∧
    (o.rmwTf ord t p).s.page = o.s.page ∧ (o.rmwTf ord t p).s.mode = o.s.mode ∧
    (o.rmwTf ord t p).s.holder = o.s.holder ∧ (o.rmwTf ord t p).s.bit = o.s.bit ∧
    (o.rmwTf ord t p).s.pc = o.s.pc ∧ (o.rmwTf ord t p).s.anchor = o.s.anchor ∧
    (o.rmwTf ord t p).s.user = o.s.user ∧
    (o.rmwTf ord t p).race = (o.race || !acqView o.s ord t (o.s.msgTf p) t (.hdr p) ||
      !acqView o.s ord t (o.s.msgTf p) t (.acc t p)) := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;>
    refine ⟨fun u k => ?_, fun q k => ?_, fun q k => ?_, fun q k => ?_, rfl, rfl, rfl, rfl, rfl,
      rfl, rfl, ?_⟩ <;>
    simp [rmwTf, touch, check, acqView, upd_apply] <;> (repeat' split) <;> simp_all

@[simp] theorem rmwTf_view (u : Tid) (k : Loc) : (o.rmwTf ord t p).s.view u k =
    if k = .acc t p then decide (u = t) else acqView o.s ord t (o.s.msgTf p) u k :=
  (o.rmwTf_spec ord t p).1 u k
@[simp] theorem rmwTf_msgTf (q : PageId) (k : Loc) : (o.rmwTf ord t p).s.msgTf q k =
    if ord.rel = true ∧ q = p then
      ((if k = .acc t p then false else o.s.msgTf p k) ||
       (if k = .acc t p then true else acqView o.s ord t (o.s.msgTf p) t k))
    else if k = .acc t p then false else o.s.msgTf q k :=
  (o.rmwTf_spec ord t p).2.1 q k
@[simp] theorem rmwTf_msgBit (q : PageId) (k : Loc) :
    (o.rmwTf ord t p).s.msgBit q k = if k = .acc t p then false else o.s.msgBit q k :=
  (o.rmwTf_spec ord t p).2.2.1 q k
@[simp] theorem rmwTf_msgSlice (q : PageId) (k : Loc) :
    (o.rmwTf ord t p).s.msgSlice q k = if k = .acc t p then false else o.s.msgSlice q k :=
  (o.rmwTf_spec ord t p).2.2.2.1 q k
@[simp] theorem rmwTf_page : (o.rmwTf ord t p).s.page = o.s.page := (o.rmwTf_spec ord t p).2.2.2.2.1
@[simp] theorem rmwTf_mode : (o.rmwTf ord t p).s.mode = o.s.mode :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.1
@[simp] theorem rmwTf_holder : (o.rmwTf ord t p).s.holder = o.s.holder :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.2.1
@[simp] theorem rmwTf_bit : (o.rmwTf ord t p).s.bit = o.s.bit :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.2.2.1
@[simp] theorem rmwTf_pc : (o.rmwTf ord t p).s.pc = o.s.pc :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.2.2.2.1
@[simp] theorem rmwTf_anchor : (o.rmwTf ord t p).s.anchor = o.s.anchor :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwTf_user : (o.rmwTf ord t p).s.user = o.s.user :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwTf_race : (o.rmwTf ord t p).race = (o.race ||
    !acqView o.s ord t (o.s.msgTf p) t (.hdr p) || !acqView o.s ord t (o.s.msgTf p) t (.acc t p)) :=
  (o.rmwTf_spec ord t p).2.2.2.2.2.2.2.2.2.2.2

@[simp] theorem acqView_apply (s : State) (m : View) (u : Tid) (k : Loc) :
    acqView s ord t m u k = if ord.acq = true ∧ u = t then s.view t k || m k else s.view u k := rfl

theorem rmwBit_spec :
    (∀ u k, (o.rmwBit ord t p).s.view u k = acqView o.s ord t (o.s.msgBit p) u k) ∧
    (∀ q k, (o.rmwBit ord t p).s.msgBit q k = if ord.rel = true ∧ q = p then
        (o.s.msgBit p k || acqView o.s ord t (o.s.msgBit p) t k) else o.s.msgBit q k) ∧
    (o.rmwBit ord t p).s.msgTf = o.s.msgTf ∧ (o.rmwBit ord t p).s.msgSlice = o.s.msgSlice ∧
    (o.rmwBit ord t p).s.page = o.s.page ∧ (o.rmwBit ord t p).s.mode = o.s.mode ∧
    (o.rmwBit ord t p).s.holder = o.s.holder ∧ (o.rmwBit ord t p).s.bit = o.s.bit ∧
    (o.rmwBit ord t p).s.pc = o.s.pc ∧ (o.rmwBit ord t p).s.anchor = o.s.anchor ∧
    (o.rmwBit ord t p).s.user = o.s.user ∧ (o.rmwBit ord t p).race = o.race := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;>
    refine ⟨fun u k => ?_, fun q k => ?_, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩ <;>
    simp [rmwBit, acqView, upd_apply] <;> (repeat' split) <;> simp_all

@[simp] theorem rmwBit_view (u : Tid) (k : Loc) :
    (o.rmwBit ord t p).s.view u k = acqView o.s ord t (o.s.msgBit p) u k :=
  (o.rmwBit_spec ord t p).1 u k
@[simp] theorem rmwBit_msgBit (q : PageId) (k : Loc) :
    (o.rmwBit ord t p).s.msgBit q k = if ord.rel = true ∧ q = p then
      (o.s.msgBit p k || acqView o.s ord t (o.s.msgBit p) t k) else o.s.msgBit q k :=
  (o.rmwBit_spec ord t p).2.1 q k
@[simp] theorem rmwBit_msgTf : (o.rmwBit ord t p).s.msgTf = o.s.msgTf := (o.rmwBit_spec ord t p).2.2.1
@[simp] theorem rmwBit_msgSlice : (o.rmwBit ord t p).s.msgSlice = o.s.msgSlice :=
  (o.rmwBit_spec ord t p).2.2.2.1
@[simp] theorem rmwBit_page : (o.rmwBit ord t p).s.page = o.s.page :=
  (o.rmwBit_spec ord t p).2.2.2.2.1
@[simp] theorem rmwBit_mode : (o.rmwBit ord t p).s.mode = o.s.mode :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.1
@[simp] theorem rmwBit_holder : (o.rmwBit ord t p).s.holder = o.s.holder :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.2.1
@[simp] theorem rmwBit_bit : (o.rmwBit ord t p).s.bit = o.s.bit :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.2.2.1
@[simp] theorem rmwBit_pc : (o.rmwBit ord t p).s.pc = o.s.pc :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.2.2.2.1
@[simp] theorem rmwBit_anchor : (o.rmwBit ord t p).s.anchor = o.s.anchor :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwBit_user : (o.rmwBit ord t p).s.user = o.s.user :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwBit_race : (o.rmwBit ord t p).race = o.race :=
  (o.rmwBit_spec ord t p).2.2.2.2.2.2.2.2.2.2.2

theorem rmwSlices_spec (js : List Nat) :
    (∀ u k, (o.rmwSlices ord t js).s.view u k =
      if ord.acq = true ∧ u = t then (o.s.view t k || js.any fun j => o.s.msgSlice j k)
      else o.s.view u k) ∧
    (∀ j k, (o.rmwSlices ord t js).s.msgSlice j k =
      if ord.rel = true ∧ j ∈ js then
        (o.s.msgSlice j k ||
          (if ord.acq = true then (o.s.view t k || js.any fun j => o.s.msgSlice j k) else o.s.view t k))
      else o.s.msgSlice j k) ∧
    (o.rmwSlices ord t js).s.msgTf = o.s.msgTf ∧ (o.rmwSlices ord t js).s.msgBit = o.s.msgBit ∧
    (o.rmwSlices ord t js).s.page = o.s.page ∧ (o.rmwSlices ord t js).s.mode = o.s.mode ∧
    (o.rmwSlices ord t js).s.holder = o.s.holder ∧ (o.rmwSlices ord t js).s.bit = o.s.bit ∧
    (o.rmwSlices ord t js).s.pc = o.s.pc ∧ (o.rmwSlices ord t js).s.anchor = o.s.anchor ∧
    (o.rmwSlices ord t js).s.user = o.s.user ∧ (o.rmwSlices ord t js).s.born = o.s.born ∧
    (o.rmwSlices ord t js).s.area = o.s.area ∧ (o.rmwSlices ord t js).s.bsize = o.s.bsize ∧
    (o.rmwSlices ord t js).s.sliceOwner = o.s.sliceOwner ∧
    (o.rmwSlices ord t js).s.lastOcc = o.s.lastOcc ∧ (o.rmwSlices ord t js).s.prior = o.s.prior ∧
    (o.rmwSlices ord t js).race = o.race := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;>
    refine ⟨fun u k => ?_, fun j k => ?_, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
      rfl, rfl, rfl, rfl⟩ <;>
    simp [rmwSlices, upd_apply] <;> (repeat' split) <;> simp_all

variable (js : List Nat)

@[simp] theorem rmwSlices_view (u : Tid) (k : Loc) :
    (o.rmwSlices ord t js).s.view u k =
      if ord.acq = true ∧ u = t then (o.s.view t k || js.any fun j => o.s.msgSlice j k)
      else o.s.view u k := (o.rmwSlices_spec ord t js).1 u k
@[simp] theorem rmwSlices_msgSlice (j : Nat) (k : Loc) :
    (o.rmwSlices ord t js).s.msgSlice j k =
      if ord.rel = true ∧ j ∈ js then
        (o.s.msgSlice j k ||
          (if ord.acq = true then (o.s.view t k || js.any fun j => o.s.msgSlice j k) else o.s.view t k))
      else o.s.msgSlice j k := (o.rmwSlices_spec ord t js).2.1 j k
@[simp] theorem rmwSlices_msgTf : (o.rmwSlices ord t js).s.msgTf = o.s.msgTf :=
  (o.rmwSlices_spec ord t js).2.2.1
@[simp] theorem rmwSlices_msgBit : (o.rmwSlices ord t js).s.msgBit = o.s.msgBit :=
  (o.rmwSlices_spec ord t js).2.2.2.1
@[simp] theorem rmwSlices_page : (o.rmwSlices ord t js).s.page = o.s.page :=
  (o.rmwSlices_spec ord t js).2.2.2.2.1
@[simp] theorem rmwSlices_mode : (o.rmwSlices ord t js).s.mode = o.s.mode :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.1
@[simp] theorem rmwSlices_holder : (o.rmwSlices ord t js).s.holder = o.s.holder :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.1
@[simp] theorem rmwSlices_bit : (o.rmwSlices ord t js).s.bit = o.s.bit :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_pc : (o.rmwSlices ord t js).s.pc = o.s.pc :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_anchor : (o.rmwSlices ord t js).s.anchor = o.s.anchor :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_user : (o.rmwSlices ord t js).s.user = o.s.user :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_born : (o.rmwSlices ord t js).s.born = o.s.born :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_area : (o.rmwSlices ord t js).s.area = o.s.area :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_bsize : (o.rmwSlices ord t js).s.bsize = o.s.bsize :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_sliceOwner : (o.rmwSlices ord t js).s.sliceOwner = o.s.sliceOwner :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_lastOcc : (o.rmwSlices ord t js).s.lastOcc = o.s.lastOcc :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_prior : (o.rmwSlices ord t js).s.prior = o.s.prior :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1
@[simp] theorem rmwSlices_race : (o.rmwSlices ord t js).race = o.race :=
  (o.rmwSlices_spec ord t js).2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2

end Out

namespace Out

variable (o : Out) (ord : Ord) (t : Tid) (l : Loc) (ls : List Loc)

theorem touchAll_field {α : Type} (f : State → α) (hf : ∀ (o : Out) (l : Loc), f (o.touch t l).s = f o.s) :
    f (o.touchAll t ls).s = f o.s := by
  induction ls generalizing o with
  | nil => rfl
  | cons l ls ih => rw [touchAll_cons, ih (o.touch t l), hf]

@[simp] theorem touch_born : (o.touch t l).s.born = o.s.born := rfl
@[simp] theorem touch_area : (o.touch t l).s.area = o.s.area := rfl
@[simp] theorem touch_bsize : (o.touch t l).s.bsize = o.s.bsize := rfl
@[simp] theorem touch_sliceOwner : (o.touch t l).s.sliceOwner = o.s.sliceOwner := rfl
@[simp] theorem touch_lastOcc : (o.touch t l).s.lastOcc = o.s.lastOcc := rfl
@[simp] theorem touch_prior : (o.touch t l).s.prior = o.s.prior := rfl
@[simp] theorem touchAll_born : (o.touchAll t ls).s.born = o.s.born :=
  touchAll_field o t ls (·.born) fun _ _ => rfl
@[simp] theorem touchAll_area : (o.touchAll t ls).s.area = o.s.area :=
  touchAll_field o t ls (·.area) fun _ _ => rfl
@[simp] theorem touchAll_bsize : (o.touchAll t ls).s.bsize = o.s.bsize :=
  touchAll_field o t ls (·.bsize) fun _ _ => rfl
@[simp] theorem touchAll_sliceOwner : (o.touchAll t ls).s.sliceOwner = o.s.sliceOwner :=
  touchAll_field o t ls (·.sliceOwner) fun _ _ => rfl
@[simp] theorem touchAll_lastOcc : (o.touchAll t ls).s.lastOcc = o.s.lastOcc :=
  touchAll_field o t ls (·.lastOcc) fun _ _ => rfl
@[simp] theorem touchAll_prior : (o.touchAll t ls).s.prior = o.s.prior :=
  touchAll_field o t ls (·.prior) fun _ _ => rfl

variable (p : PageId)

theorem rmwTf_fields :
    (o.rmwTf ord t p).s.born = o.s.born ∧ (o.rmwTf ord t p).s.area = o.s.area ∧
    (o.rmwTf ord t p).s.bsize = o.s.bsize ∧ (o.rmwTf ord t p).s.sliceOwner = o.s.sliceOwner ∧
    (o.rmwTf ord t p).s.lastOcc = o.s.lastOcc ∧ (o.rmwTf ord t p).s.prior = o.s.prior := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;> exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

@[simp] theorem rmwTf_born : (o.rmwTf ord t p).s.born = o.s.born := (o.rmwTf_fields ord t p).1
@[simp] theorem rmwTf_area : (o.rmwTf ord t p).s.area = o.s.area := (o.rmwTf_fields ord t p).2.1
@[simp] theorem rmwTf_bsize : (o.rmwTf ord t p).s.bsize = o.s.bsize := (o.rmwTf_fields ord t p).2.2.1
@[simp] theorem rmwTf_sliceOwner : (o.rmwTf ord t p).s.sliceOwner = o.s.sliceOwner :=
  (o.rmwTf_fields ord t p).2.2.2.1
@[simp] theorem rmwTf_lastOcc : (o.rmwTf ord t p).s.lastOcc = o.s.lastOcc :=
  (o.rmwTf_fields ord t p).2.2.2.2.1
@[simp] theorem rmwTf_prior : (o.rmwTf ord t p).s.prior = o.s.prior :=
  (o.rmwTf_fields ord t p).2.2.2.2.2

theorem rmwBit_fields :
    (o.rmwBit ord t p).s.born = o.s.born ∧ (o.rmwBit ord t p).s.area = o.s.area ∧
    (o.rmwBit ord t p).s.bsize = o.s.bsize ∧ (o.rmwBit ord t p).s.sliceOwner = o.s.sliceOwner ∧
    (o.rmwBit ord t p).s.lastOcc = o.s.lastOcc ∧ (o.rmwBit ord t p).s.prior = o.s.prior := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;> exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

@[simp] theorem rmwBit_born : (o.rmwBit ord t p).s.born = o.s.born := (o.rmwBit_fields ord t p).1
@[simp] theorem rmwBit_area : (o.rmwBit ord t p).s.area = o.s.area := (o.rmwBit_fields ord t p).2.1
@[simp] theorem rmwBit_bsize : (o.rmwBit ord t p).s.bsize = o.s.bsize := (o.rmwBit_fields ord t p).2.2.1
@[simp] theorem rmwBit_sliceOwner : (o.rmwBit ord t p).s.sliceOwner = o.s.sliceOwner :=
  (o.rmwBit_fields ord t p).2.2.2.1
@[simp] theorem rmwBit_lastOcc : (o.rmwBit ord t p).s.lastOcc = o.s.lastOcc :=
  (o.rmwBit_fields ord t p).2.2.2.2.1
@[simp] theorem rmwBit_prior : (o.rmwBit ord t p).s.prior = o.s.prior :=
  (o.rmwBit_fields ord t p).2.2.2.2.2

end Out

/-! ## Results of the page operations -/

namespace Page

theorem alloc_eq {p pg : Page} {b : Nat} (h : p.alloc = some (b, pg)) :
    b ∈ p.free ∧
      pg = { p with free := p.free.tail, allocated := b :: p.allocated, used := p.used + 1 } := by
  unfold alloc at h
  split at h
  · cases h
  · rename_i rest hf; cases h; simp [hf]

theorem freeLocal_eq {p pg : Page} {b : Nat} (h : p.freeLocal b = some pg) :
    b ∈ p.allocated ∧ pg = { p with localFree := b :: p.localFree,
                                    allocated := p.allocated.erase b, used := p.used - 1 } := by
  unfold freeLocal at h
  split at h
  · rename_i hb; cases h; exact ⟨hb, rfl⟩
  · cases h

theorem pushTF_eq {p pg : Page} {b : Nat} (h : p.pushTF b = some pg) :
    b ∈ p.allocated ∧ pg = { p with tf := b :: p.tf, allocated := p.allocated.erase b } := by
  unfold pushTF at h
  split at h
  · rename_i hb; cases h; exact ⟨hb, rfl⟩
  · cases h

theorem extend_eq {p pg : Page} {n : Nat} (h : p.extend n = some pg) :
    p.capacity + n ≤ p.reserved ∧
      pg = { p with free := p.free ++ List.range' p.capacity n, capacity := p.capacity + n } := by
  unfold extend at h
  split at h
  · rename_i hc; cases h; exact ⟨hc, rfl⟩
  · cases h

end Page

theorem Sufficient.acq {ord : Orders} (hs : Sufficient ord) {x : Site}
    (h : (requiredOrders x).acq = true) : (ord x).acq = true := (hs x).1 h

theorem Sufficient.rel {ord : Orders} (hs : Sufficient ord) {x : Site}
    (h : (requiredOrders x).rel = true) : (ord x).rel = true := (hs x).2 h

end Rimalloc.Model
