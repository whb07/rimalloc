import Rimalloc.Model.Invariant
import Rimalloc.Proofs.SimpAttr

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
  boff : s'.boff q = s.boff q
  uadj : s'.uadj q = s.uadj q
  preg : s'.preg q = s.preg q
  xhist : s'.xhist q = s.xhist q
  xown : s'.xown q = s.xown q
  pending : s'.pending q = s.pending q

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
    rw [f.born, f.bsize, f.area, f.boff, f.preg]
    exact h.geom hd
  · rw [f.uadj, f.bsize, f.boff, f.preg]; exact h.adjIn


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


@[simp, xsimp] theorem touch_xhist : (o.touch t l).s.xhist = o.s.xhist := rfl
@[simp, xsimp] theorem touchAll_xhist : (o.touchAll t ls).s.xhist = o.s.xhist :=
  touchAll_field o t ls (·.xhist) fun _ _ => rfl
@[simp, xsimp] theorem touch_boff : (o.touch t l).s.boff = o.s.boff := rfl
@[simp, xsimp] theorem touchAll_boff : (o.touchAll t ls).s.boff = o.s.boff :=
  touchAll_field o t ls (·.boff) fun _ _ => rfl
@[simp, xsimp] theorem touch_uadj : (o.touch t l).s.uadj = o.s.uadj := rfl
@[simp, xsimp] theorem touchAll_uadj : (o.touchAll t ls).s.uadj = o.s.uadj :=
  touchAll_field o t ls (·.uadj) fun _ _ => rfl
@[simp, xsimp] theorem touch_pending : (o.touch t l).s.pending = o.s.pending := rfl
@[simp, xsimp] theorem touchAll_pending : (o.touchAll t ls).s.pending = o.s.pending :=
  touchAll_field o t ls (·.pending) fun _ _ => rfl
@[simp, xsimp] theorem touch_pmap : (o.touch t l).s.pmap = o.s.pmap := rfl
@[simp, xsimp] theorem touchAll_pmap : (o.touchAll t ls).s.pmap = o.s.pmap :=
  touchAll_field o t ls (·.pmap) fun _ _ => rfl
@[simp, xsimp] theorem touch_preg : (o.touch t l).s.preg = o.s.preg := rfl
@[simp, xsimp] theorem touchAll_preg : (o.touchAll t ls).s.preg = o.s.preg :=
  touchAll_field o t ls (·.preg) fun _ _ => rfl

variable (p : PageId)

theorem rmw_new_fields :
    ((o.rmwTf ord t p).s.xhist = o.s.xhist ∧ (o.rmwTf ord t p).s.boff = o.s.boff ∧
      (o.rmwTf ord t p).s.uadj = o.s.uadj ∧ (o.rmwTf ord t p).s.pending = o.s.pending ∧
      (o.rmwTf ord t p).s.pmap = o.s.pmap ∧ (o.rmwTf ord t p).s.preg = o.s.preg) ∧
    ((o.rmwBit ord t p).s.xhist = o.s.xhist ∧ (o.rmwBit ord t p).s.boff = o.s.boff ∧
      (o.rmwBit ord t p).s.uadj = o.s.uadj ∧ (o.rmwBit ord t p).s.pending = o.s.pending ∧
      (o.rmwBit ord t p).s.pmap = o.s.pmap ∧ (o.rmwBit ord t p).s.preg = o.s.preg) := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;> exact ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl⟩, ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩⟩

@[simp, xsimp] theorem rmwTf_xhist : (o.rmwTf ord t p).s.xhist = o.s.xhist := (o.rmw_new_fields ord t p).1.1
@[simp, xsimp] theorem rmwBit_xhist : (o.rmwBit ord t p).s.xhist = o.s.xhist := (o.rmw_new_fields ord t p).2.1
@[simp, xsimp] theorem rmwTf_boff : (o.rmwTf ord t p).s.boff = o.s.boff := (o.rmw_new_fields ord t p).1.2.1
@[simp, xsimp] theorem rmwBit_boff : (o.rmwBit ord t p).s.boff = o.s.boff := (o.rmw_new_fields ord t p).2.2.1
@[simp, xsimp] theorem rmwTf_uadj : (o.rmwTf ord t p).s.uadj = o.s.uadj := (o.rmw_new_fields ord t p).1.2.2.1
@[simp, xsimp] theorem rmwBit_uadj : (o.rmwBit ord t p).s.uadj = o.s.uadj := (o.rmw_new_fields ord t p).2.2.2.1
@[simp, xsimp] theorem rmwTf_pending : (o.rmwTf ord t p).s.pending = o.s.pending := (o.rmw_new_fields ord t p).1.2.2.2.1
@[simp, xsimp] theorem rmwBit_pending : (o.rmwBit ord t p).s.pending = o.s.pending := (o.rmw_new_fields ord t p).2.2.2.2.1
@[simp, xsimp] theorem rmwTf_pmap : (o.rmwTf ord t p).s.pmap = o.s.pmap := (o.rmw_new_fields ord t p).1.2.2.2.2.1
@[simp, xsimp] theorem rmwBit_pmap : (o.rmwBit ord t p).s.pmap = o.s.pmap := (o.rmw_new_fields ord t p).2.2.2.2.2.1
@[simp, xsimp] theorem rmwTf_preg : (o.rmwTf ord t p).s.preg = o.s.preg := (o.rmw_new_fields ord t p).1.2.2.2.2.2
@[simp, xsimp] theorem rmwBit_preg : (o.rmwBit ord t p).s.preg = o.s.preg := (o.rmw_new_fields ord t p).2.2.2.2.2.2

theorem rmwSlices_new_fields (js : List Nat) :
    (o.rmwSlices ord t js).s.xhist = o.s.xhist ∧ (o.rmwSlices ord t js).s.boff = o.s.boff ∧
    (o.rmwSlices ord t js).s.uadj = o.s.uadj ∧ (o.rmwSlices ord t js).s.pending = o.s.pending ∧
    (o.rmwSlices ord t js).s.pmap = o.s.pmap ∧ (o.rmwSlices ord t js).s.preg = o.s.preg := by
  obtain ⟨a, r⟩ := ord
  cases a <;> cases r <;> exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩

@[simp, xsimp] theorem rmwSlices_xhist (js : List Nat) : (o.rmwSlices ord t js).s.xhist = o.s.xhist :=
  (o.rmwSlices_new_fields ord t js).1
@[simp, xsimp] theorem rmwSlices_boff (js : List Nat) : (o.rmwSlices ord t js).s.boff = o.s.boff :=
  (o.rmwSlices_new_fields ord t js).2.1
@[simp, xsimp] theorem rmwSlices_uadj (js : List Nat) : (o.rmwSlices ord t js).s.uadj = o.s.uadj :=
  (o.rmwSlices_new_fields ord t js).2.2.1
@[simp, xsimp] theorem rmwSlices_pending (js : List Nat) : (o.rmwSlices ord t js).s.pending = o.s.pending :=
  (o.rmwSlices_new_fields ord t js).2.2.2.1
@[simp, xsimp] theorem rmwSlices_pmap (js : List Nat) : (o.rmwSlices ord t js).s.pmap = o.s.pmap :=
  (o.rmwSlices_new_fields ord t js).2.2.2.2.1
@[simp, xsimp] theorem rmwSlices_preg (js : List Nat) : (o.rmwSlices ord t js).s.preg = o.s.preg :=
  (o.rmwSlices_new_fields ord t js).2.2.2.2.2

/-! ### The thread-id word -/

variable (f : XWord → XWord) (k : Nat)

@[simp, xsimp] theorem xappend_race : (o.xappend t p f).race = o.race := rfl
@[simp, xsimp] theorem xappend_xhist : (o.xappend t p f).s.xhist =
    upd o.s.xhist p (o.s.xhist p ++ [f ((o.s.xhist p).getLast?.getD XWord.default)]) := rfl
@[simp, xsimp] theorem xappend_view (u : Tid) (k' : Loc) : (o.xappend t p f).s.view u k' =
    if k' = .xw p (o.s.xhist p).length then decide (u = t) else o.s.view u k' := rfl
@[simp, xsimp] theorem xappend_msgTf (q : PageId) (k' : Loc) : (o.xappend t p f).s.msgTf q k' =
    if k' = .xw p (o.s.xhist p).length then false else o.s.msgTf q k' := rfl
@[simp, xsimp] theorem xappend_msgBit (q : PageId) (k' : Loc) : (o.xappend t p f).s.msgBit q k' =
    if k' = .xw p (o.s.xhist p).length then false else o.s.msgBit q k' := rfl
@[simp, xsimp] theorem xappend_msgSlice (j : Nat) (k' : Loc) : (o.xappend t p f).s.msgSlice j k' =
    if k' = .xw p (o.s.xhist p).length then false else o.s.msgSlice j k' := rfl
@[simp, xsimp] theorem xappend_page : (o.xappend t p f).s.page = o.s.page := rfl
@[simp, xsimp] theorem xappend_mode : (o.xappend t p f).s.mode = o.s.mode := rfl
@[simp, xsimp] theorem xappend_holder : (o.xappend t p f).s.holder = o.s.holder := rfl
@[simp, xsimp] theorem xappend_bit : (o.xappend t p f).s.bit = o.s.bit := rfl
@[simp, xsimp] theorem xappend_pc : (o.xappend t p f).s.pc = o.s.pc := rfl
@[simp, xsimp] theorem xappend_anchor : (o.xappend t p f).s.anchor = o.s.anchor := rfl
@[simp, xsimp] theorem xappend_user : (o.xappend t p f).s.user = o.s.user := rfl
@[simp, xsimp] theorem xappend_born : (o.xappend t p f).s.born = o.s.born := rfl
@[simp, xsimp] theorem xappend_area : (o.xappend t p f).s.area = o.s.area := rfl
@[simp, xsimp] theorem xappend_bsize : (o.xappend t p f).s.bsize = o.s.bsize := rfl
@[simp, xsimp] theorem xappend_sliceOwner : (o.xappend t p f).s.sliceOwner = o.s.sliceOwner := rfl
@[simp, xsimp] theorem xappend_lastOcc : (o.xappend t p f).s.lastOcc = o.s.lastOcc := rfl
@[simp, xsimp] theorem xappend_prior : (o.xappend t p f).s.prior = o.s.prior := rfl
@[simp, xsimp] theorem xappend_boff : (o.xappend t p f).s.boff = o.s.boff := rfl
@[simp, xsimp] theorem xappend_uadj : (o.xappend t p f).s.uadj = o.s.uadj := rfl
@[simp, xsimp] theorem xappend_pending : (o.xappend t p f).s.pending = o.s.pending := rfl
@[simp, xsimp] theorem xappend_pmap : (o.xappend t p f).s.pmap = o.s.pmap := rfl
@[simp, xsimp] theorem xappend_preg : (o.xappend t p f).s.preg = o.s.preg := rfl

@[simp, xsimp] theorem xread_race : (o.xread t p k).race = o.race := rfl
@[simp, xsimp] theorem xread_view (u : Tid) (k' : Loc) : (o.xread t p k).s.view u k' =
    if u = t ∧ k' = .xw p k then true else o.s.view u k' := by
  simp only [xread, upd_apply]; split <;> split <;> simp_all
@[simp, xsimp] theorem xread_page : (o.xread t p k).s.page = o.s.page := rfl
@[simp, xsimp] theorem xread_mode : (o.xread t p k).s.mode = o.s.mode := rfl
@[simp, xsimp] theorem xread_holder : (o.xread t p k).s.holder = o.s.holder := rfl
@[simp, xsimp] theorem xread_bit : (o.xread t p k).s.bit = o.s.bit := rfl
@[simp, xsimp] theorem xread_pc : (o.xread t p k).s.pc = o.s.pc := rfl
@[simp, xsimp] theorem xread_anchor : (o.xread t p k).s.anchor = o.s.anchor := rfl
@[simp, xsimp] theorem xread_user : (o.xread t p k).s.user = o.s.user := rfl
@[simp, xsimp] theorem xread_born : (o.xread t p k).s.born = o.s.born := rfl
@[simp, xsimp] theorem xread_area : (o.xread t p k).s.area = o.s.area := rfl
@[simp, xsimp] theorem xread_bsize : (o.xread t p k).s.bsize = o.s.bsize := rfl
@[simp, xsimp] theorem xread_sliceOwner : (o.xread t p k).s.sliceOwner = o.s.sliceOwner := rfl
@[simp, xsimp] theorem xread_lastOcc : (o.xread t p k).s.lastOcc = o.s.lastOcc := rfl
@[simp, xsimp] theorem xread_prior : (o.xread t p k).s.prior = o.s.prior := rfl
@[simp, xsimp] theorem xread_boff : (o.xread t p k).s.boff = o.s.boff := rfl
@[simp, xsimp] theorem xread_uadj : (o.xread t p k).s.uadj = o.s.uadj := rfl
@[simp, xsimp] theorem xread_pending : (o.xread t p k).s.pending = o.s.pending := rfl
@[simp, xsimp] theorem xread_pmap : (o.xread t p k).s.pmap = o.s.pmap := rfl
@[simp, xsimp] theorem xread_preg : (o.xread t p k).s.preg = o.s.preg := rfl
@[simp, xsimp] theorem xread_xhist : (o.xread t p k).s.xhist = o.s.xhist := rfl
@[simp, xsimp] theorem xread_msgTf : (o.xread t p k).s.msgTf = o.s.msgTf := rfl
@[simp, xsimp] theorem xread_msgBit : (o.xread t p k).s.msgBit = o.s.msgBit := rfl
@[simp, xsimp] theorem xread_msgSlice : (o.xread t p k).s.msgSlice = o.s.msgSlice := rfl


@[simp, xsimp] theorem touch_xown : (o.touch t l).s.xown = o.s.xown := rfl
@[simp, xsimp] theorem touchAll_xown : (o.touchAll t ls).s.xown = o.s.xown :=
  touchAll_field o t ls (·.xown) fun _ _ => rfl
@[simp, xsimp] theorem rmwTf_xown : (o.rmwTf ord t p).s.xown = o.s.xown := by
  obtain ⟨a, r⟩ := ord; cases a <;> cases r <;> rfl
@[simp, xsimp] theorem rmwBit_xown : (o.rmwBit ord t p).s.xown = o.s.xown := by
  obtain ⟨a, r⟩ := ord; cases a <;> cases r <;> rfl
@[simp, xsimp] theorem rmwSlices_xown (js : List Nat) : (o.rmwSlices ord t js).s.xown = o.s.xown := by
  obtain ⟨a, r⟩ := ord; cases a <;> cases r <;> rfl
@[simp, xsimp] theorem xappend_xown : (o.xappend t p f).s.xown = o.s.xown := rfl
@[simp, xsimp] theorem xread_xown : (o.xread t p k).s.xown = o.s.xown := rfl
@[simp] theorem checkAll_xown' : (o.checkAll t ls).s.xown = o.s.xown := by simp

theorem xwrite_eq : o.xwrite t p f =
    { o.xappend t p f with s := { (o.xappend t p f).s with
        xown := upd o.s.xown p (o.s.xhist p).length } } := rfl


@[simp, xsimp] theorem xwrite_race : (o.xwrite t p f).race = o.race := rfl
@[simp, xsimp] theorem xwrite_view : (o.xwrite t p f).s.view = (o.xappend t p f).s.view := rfl
@[simp, xsimp] theorem xwrite_msgTf : (o.xwrite t p f).s.msgTf = (o.xappend t p f).s.msgTf := rfl
@[simp, xsimp] theorem xwrite_msgBit : (o.xwrite t p f).s.msgBit = (o.xappend t p f).s.msgBit := rfl
@[simp, xsimp] theorem xwrite_msgSlice : (o.xwrite t p f).s.msgSlice = (o.xappend t p f).s.msgSlice := rfl
@[simp, xsimp] theorem xwrite_page : (o.xwrite t p f).s.page = (o.xappend t p f).s.page := rfl
@[simp, xsimp] theorem xwrite_mode : (o.xwrite t p f).s.mode = (o.xappend t p f).s.mode := rfl
@[simp, xsimp] theorem xwrite_holder : (o.xwrite t p f).s.holder = (o.xappend t p f).s.holder := rfl
@[simp, xsimp] theorem xwrite_bit : (o.xwrite t p f).s.bit = (o.xappend t p f).s.bit := rfl
@[simp, xsimp] theorem xwrite_pc : (o.xwrite t p f).s.pc = (o.xappend t p f).s.pc := rfl
@[simp, xsimp] theorem xwrite_anchor : (o.xwrite t p f).s.anchor = (o.xappend t p f).s.anchor := rfl
@[simp, xsimp] theorem xwrite_user : (o.xwrite t p f).s.user = (o.xappend t p f).s.user := rfl
@[simp, xsimp] theorem xwrite_born : (o.xwrite t p f).s.born = (o.xappend t p f).s.born := rfl
@[simp, xsimp] theorem xwrite_area : (o.xwrite t p f).s.area = (o.xappend t p f).s.area := rfl
@[simp, xsimp] theorem xwrite_bsize : (o.xwrite t p f).s.bsize = (o.xappend t p f).s.bsize := rfl
@[simp, xsimp] theorem xwrite_sliceOwner : (o.xwrite t p f).s.sliceOwner = (o.xappend t p f).s.sliceOwner := rfl
@[simp, xsimp] theorem xwrite_lastOcc : (o.xwrite t p f).s.lastOcc = (o.xappend t p f).s.lastOcc := rfl
@[simp, xsimp] theorem xwrite_prior : (o.xwrite t p f).s.prior = (o.xappend t p f).s.prior := rfl
@[simp, xsimp] theorem xwrite_boff : (o.xwrite t p f).s.boff = (o.xappend t p f).s.boff := rfl
@[simp, xsimp] theorem xwrite_uadj : (o.xwrite t p f).s.uadj = (o.xappend t p f).s.uadj := rfl
@[simp, xsimp] theorem xwrite_pending : (o.xwrite t p f).s.pending = (o.xappend t p f).s.pending := rfl
@[simp, xsimp] theorem xwrite_pmap : (o.xwrite t p f).s.pmap = (o.xappend t p f).s.pmap := rfl
@[simp, xsimp] theorem xwrite_preg : (o.xwrite t p f).s.preg = (o.xappend t p f).s.preg := rfl
@[simp, xsimp] theorem xwrite_xhist : (o.xwrite t p f).s.xhist = (o.xappend t p f).s.xhist := rfl
@[simp, xsimp] theorem xwrite_xown : (o.xwrite t p f).s.xown = upd o.s.xown p (o.s.xhist p).length := rfl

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
