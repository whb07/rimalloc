import Rimalloc.Proofs.PageInv
import Rimalloc.Proofs.Step

/-!
# L2: the protocol invariant is inductive and no step races

`step_preserves`: from a state satisfying `Inv`, every enabled step of the
model, with any orderings at least as strong as `requiredOrders`, is free of
data races and leads to a state satisfying `Inv`. With `inv_init` this covers
every reachable state (`reachable_inv`, `reachable_raceFree`).

Each action has its own theorem. The page the action works on is checked
field by field. Every other page is covered by the frame lemma
(`Frame.pageInv`).
-/

namespace Rimalloc.Model

open Page

/-! ## `afterIdx` -/

theorem afterIdx_cons_self (b : Nat) (l : List Nat) : afterIdx b (b :: l) = 1 := by
  simp [afterIdx]

theorem afterIdx_cons_ne {a b : Nat} (l : List Nat) (h : a ≠ b) :
    afterIdx a (b :: l) = afterIdx a l + 1 := by
  simp [afterIdx, List.idxOf_cons, Ne.symm h]

theorem mem_take_afterIdx {b : Nat} {l : List Nat} (h : b ∈ l) : b ∈ l.take (afterIdx b l) := by
  induction l with
  | nil => simp at h
  | cons x l ih =>
    by_cases e : b = x
    · subst e; simp [afterIdx_cons_self]
    · rw [afterIdx_cons_ne l e]
      simp only [List.take_succ_cons, List.mem_cons]
      exact Or.inr (ih (by simpa [e] using h))

theorem afterIdx_take {b : Nat} {l : List Nat} (h : b ∈ l) :
    afterIdx b (l.take (afterIdx b l)) = afterIdx b l := by
  induction l with
  | nil => simp at h
  | cons x l ih =>
    by_cases e : b = x
    · subst e; simp [afterIdx_cons_self]
    · rw [afterIdx_cons_ne l e, List.take_succ_cons, afterIdx_cons_ne _ e,
        ih (by simpa [e] using h)]

theorem drop_take_afterIdx {b : Nat} {l : List Nat} (h : b ∈ l) :
    (l.take (afterIdx b l)).drop (afterIdx b (l.take (afterIdx b l))) = [] := by
  rw [afterIdx_take h]; simp

theorem drop_afterIdx_cons {a b : Nat} (l : List Nat) (h : a ≠ b) :
    (b :: l).drop (afterIdx a (b :: l)) = l.drop (afterIdx a l) := by
  rw [afterIdx_cons_ne l h]; rfl

theorem drop_afterIdx_cons_self (b : Nat) (l : List Nat) :
    (b :: l).drop (afterIdx b (b :: l)) = l := by
  rw [afterIdx_cons_self]; rfl

theorem mem_take_or_drop {x n : Nat} {l : List Nat} (h : x ∈ l) : x ∈ l.take n ∨ x ∈ l.drop n := by
  rw [← List.take_append_drop n l] at h
  exact List.mem_append.1 h

/-! ## Tactics -/

theorem Inv.of_step {c : Cfg} {s s' : State} (p : PageId) (inv : Inv c s)
    (hp : PageInv c s' p) (hf : ∀ q, q ≠ p → Frame s s' q)
    (ha : ∀ t p, s'.view t (.acc t p) = true) : Inv c s' :=
  ⟨fun q => if h : q = p then h ▸ hp else (hf q h).pageInv (inv.page q), ha⟩

/-- Everything a step does, in terms of the state before it. -/
macro "step_simp" : tactic => `(tactic| simp only [Out.map_s, Out.map_race,
  Out.touch_race, Out.touch_view, Out.touch_msgTf, Out.touch_msgBit, Out.touch_msgArena,
  Out.touch_page, Out.touch_mode, Out.touch_holder, Out.touch_bit, Out.touch_pc,
  Out.touch_anchor, Out.touch_user,
  Out.touchAll_race, Out.touchAll_view, Out.touchAll_msgTf, Out.touchAll_msgBit,
  Out.touchAll_msgArena, Out.touchAll_page, Out.touchAll_mode, Out.touchAll_holder,
  Out.touchAll_bit, Out.touchAll_pc, Out.touchAll_anchor, Out.touchAll_user,
  Out.checkAll_s, Out.checkAll_race, Out.check_s, Out.check_race,
  Out.rmwTf_race, Out.rmwTf_view, Out.rmwTf_msgTf, Out.rmwTf_msgBit, Out.rmwTf_msgArena,
  Out.rmwTf_page, Out.rmwTf_mode, Out.rmwTf_holder, Out.rmwTf_bit, Out.rmwTf_pc,
  Out.rmwTf_anchor, Out.rmwTf_user,
  Out.rmwBit_race, Out.rmwBit_view, Out.rmwBit_msgBit, Out.rmwBit_msgTf, Out.rmwBit_msgArena,
  Out.rmwBit_page, Out.rmwBit_mode, Out.rmwBit_holder, Out.rmwBit_bit, Out.rmwBit_pc,
  Out.rmwBit_anchor, Out.rmwBit_user,
  Out.rmwArena_race, Out.rmwArena_view, Out.rmwArena_msgArena, Out.rmwArena_msgTf,
  Out.rmwArena_msgBit, Out.rmwArena_page, Out.rmwArena_mode, Out.rmwArena_holder,
  Out.rmwArena_bit, Out.rmwArena_pc, Out.rmwArena_anchor, Out.rmwArena_user,
  Page.collectFrom_free, Page.collectFrom_localFree, Page.collectFrom_tf,
  Page.collectFrom_allocated, Page.collectFrom_capacity, Page.collectFrom_reserved,
  Page.moveLocal_free, Page.moveLocal_localFree, Page.moveLocal_tf, Page.moveLocal_allocated,
  Page.moveLocal_capacity, Page.moveLocal_reserved, List.take_zero, List.drop_zero,
  Loc.blk.injEq, Loc.acc.injEq, Loc.fields.injEq, Loc.hdr.injEq, reduceCtorEq,
  Pc.claiming.injEq, Pc.rearm.injEq, Mode.theap.injEq, Option.some.injEq, exists_eq_right,
  exists_eq_left, Nat.one_mul, decide_true, decide_false, and_self, and_false, false_and, exists_false, List.not_mem_nil, not_false_eq_true, false_or, or_false,
  ↓reduceIte, ite_true, ite_false, true_and, and_true, not_true_eq_false, not_false_eq_true,
  Out.acqView_apply, upd_apply, ite_app, View.join_apply, Claiming, BitCov,
  pageLocs, accLocs, blkLocs, List.mem_cons, List.mem_map, List.mem_append, List.mem_range,
  List.any_cons, List.any_nil, List.any_map, List.any_eq_false, Bool.or_false,
  Bool.false_or, Bool.not_eq_true', Bool.not_eq_false', Bool.or_eq_false_iff, ne_eq])

/-- A step leaves every other page alone. -/
macro "frame_tac" : tactic => `(tactic| (
  intro q hq
  have hq' := Ne.symm hq
  constructor <;> (intros; try (cases (‹Loc›))) <;> step_simp <;> (try simp_all) <;> grind))

set_option hygiene false in
macro "unpack" h:ident : tactic => `(tactic| (
  obtain ⟨live, deadHolder, bitMapped, theapHolder, claimedHolder, holderLt, claimer,
      claimerUnique, waitEnds, userAlloc, allocUser, notStranded, anchor, anchorMode, ownFields,
      ownBlocks,
      tfBlocks, freeFields, freeBlocks, anchorBlocks, userView, claimerHdr, claimerBit, bitHdr,
      accHeld, accFree, deadArena⟩ := $h
  simp only [Claiming, BitCov] at *))

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

/-! ## The actions -/

theorem step_abandon {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.abandon t p) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
    refine ⟨by step_simp; exact ((inv.page p).ownFields t gh).1,
      Inv.of_step p inv ?_ (by frame_tac) (by intro t' p'; step_simp; simp [inv.ownAcc])⟩
    have hp := inv.page p; unpack hp
    constructor <;> (try step_simp) <;> grind
  · cases h

/-- The page a holder works on is live, and its data satisfies the L1 invariant. -/
theorem live_of_holder {p : PageId} {t : Tid} (hp : PageInv c s p) (h : s.holder p = some t) :
    s.mode p ≠ .dead ∧ (s.page p).Inv ∧ (s.page p).reserved = c.blocks := by
  have nd : s.mode p ≠ .dead := fun e => by simp [hp.deadHolder e] at h
  exact ⟨nd, hp.live nd⟩

theorem live_of_user {p : PageId} {t : Tid} {b : Nat} (hp : PageInv c s p) (h : s.user p b = some t) :
    s.mode p ≠ .dead ∧ (s.page p).Inv ∧ (s.page p).reserved = c.blocks := by
  have nd := (hp.userAlloc b t h).2.1
  exact ⟨nd, hp.live nd⟩

theorem step_init {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.init t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hA : (ord .pageAlloc).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gt, gm⟩ := g; cases h
    have hp := inv.page p
    have da := hp.deadArena gm
    have daH : s.msgArena p (.hdr p) = true := da _ (by simp [pageLocs])
    have daF : s.msgArena p (.fields p) = true := da _ (by simp [pageLocs])
    have daB : ∀ i < c.blocks, s.msgArena p (.blk p i) = true := fun i hi => da _ (by simp [pageLocs, hi])
    have daA : ∀ u < c.threads, s.msgArena p (.acc u p) = true := fun u hu => da _ (by simp [accLocs, hu])
    clear da
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; grind
    · unpack hp
      have ie := inv_empty c.blocks
      constructor <;> (try step_simp) <;> grind [Page.empty]
    · intro t' p'; step_simp; grind
  · cases h

theorem step_release {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.release t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hR : (ord .pageFree).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gu⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
    have ⟨ha0, ht0⟩ := pinv.used_zero gu
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; exact hp.ownFields t gh
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_alloc {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.alloc t p) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i gh
    split at h
    · rename_i b pg heq
      cases h
      have hp := inv.page p
      obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
      have pinv' := inv_alloc heq pinv
      obtain ⟨hb, rfl⟩ := alloc_eq heq
      have hbt : b ∉ (s.page p).tf := fun m => pinv.free_not_tf hb m
      have hba : b ∉ (s.page p).allocated := fun m => pinv.free_not_allocated hb m
      have hblt : b < c.blocks := pres ▸ pinv.free_lt hb
      have ha := inv.ownAcc
      refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · step_simp; exact ⟨(hp.ownFields t gh).1, hp.ownBlocks t gh b hblt hba hbt⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

theorem step_freeLocal {t : Tid} {p : PageId} {b : Nat} (inv : Inv c s)
    (h : step c ord s (.freeLocal t p b) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gu⟩ := g
    split at h
    · rename_i pg heq
      cases h
      have hp := inv.page p
      obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
      have pinv' := inv_freeLocal heq pinv
      obtain ⟨hb, rfl⟩ := freeLocal_eq heq
      have hbt : b ∉ (s.page p).tf := fun m => pinv.tf_not_allocated m hb
      have hblt : b < c.blocks := pres ▸ pinv.allocated_lt hb
      have er := fun x => pinv.mem_erase_allocated (b := b) (x := x)
      have ha := inv.ownAcc
      refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · step_simp; exact ⟨(hp.userView b t gu).1, (hp.ownFields t gh).1⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

theorem step_collect {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.collect t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hA : (ord .collect).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gt⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
    have pinv' := inv_collectFrom 0 pinv
    have tlt := fun x (m : x ∈ (s.page p).tf) => pres ▸ pinv.tf_lt m
    have tna := fun x (m : x ∈ (s.page p).tf) => pinv.tf_not_allocated m
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; unpack hp; grind
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_collectPartly {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.collectPartly t p) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i b hb
    split at h
    · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
      have hp := inv.page p
      obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
      have pinv' := inv_collectFrom (afterIdx b (s.page p).tf) pinv
      have tlt := fun x (m : x ∈ (s.page p).tf) => pres ▸ pinv.tf_lt m
      have tna := fun x (m : x ∈ (s.page p).tf) => pinv.tf_not_allocated m
      have mt := mem_take_afterIdx gm
      have dt := drop_take_afterIdx gm
      have tod := fun x => mem_take_or_drop (x := x) (n := afterIdx b (s.page p).tf)
        (l := (s.page p).tf)
      have mtd := fun x (m : x ∈ (s.page p).tf.drop (afterIdx b (s.page p).tf)) =>
        List.mem_of_mem_drop m
      have mtt := fun x (m : x ∈ (s.page p).tf.take (afterIdx b (s.page p).tf)) =>
        List.mem_of_mem_take m
      have ha := inv.ownAcc
      refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · step_simp; unpack hp; grind
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

theorem step_moveLocal {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.moveLocal t p) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i gh; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
    have pinv' := inv_moveLocal pinv
    have llt := fun x (m : x ∈ (s.page p).localFree) => pres ▸ pinv.localFree_lt m
    have lnt := fun x (m : x ∈ (s.page p).localFree) => pinv.localFree_not_tf m
    have lna := fun x (m : x ∈ (s.page p).localFree) => pinv.localFree_not_allocated m
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; unpack hp; grind
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_extend {t : Tid} {p : PageId} {n : Nat} (inv : Inv c s)
    (h : step c ord s (.extend t p n) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i gh
    split at h
    · rename_i pg heq
      cases h
      have hp := inv.page p
      obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
      have pinv' := inv_extend heq pinv
      obtain ⟨hc, rfl⟩ := extend_eq heq
      have nm := fun i (hi : (s.page p).capacity ≤ i) => pinv.not_mem_of_capacity_le hi
      simp only [blocks, List.mem_append, not_or] at nm
      have ha := inv.ownAcc
      refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · step_simp; unpack hp; simp only [List.mem_range'] at *; grind
      · unpack hp
        constructor
        case ownBlocks =>
          step_simp
          intro t1 h1 b hb ha ht
          split
          · rw [gh] at h1; cases h1; simp
          · exact ownBlocks t1 h1 b hb ha ht
        all_goals (try step_simp) <;> (try simp only [List.mem_range'] at *) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

theorem step_map {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.map t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hR : (ord .mapSet).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; exact (hp.ownFields t gh).1
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_unmap {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.unmap t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hA : (ord .unmapClear).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gb⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; grind [(hp.ownFields t gh).1]
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_reclaim {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.reclaim t p) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; exact (hp.ownFields t gh).1
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_unown {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.unown t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hR : (ord .unown).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gu⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
    have hne := pinv.allocated_ne_nil gu
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; grind [hp.ownFields t gh]
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_push {t : Tid} {p : PageId} {b : Nat} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.push t p b) = some o) : o.race = false ∧ Inv c o.s := by
  have hA : (ord .push).acq = true := hs.acq rfl
  have hR : (ord .push).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i gu
    split at h
    · rename_i pg heq
      cases h
      have hp := inv.page p
      obtain ⟨nd, pinv, pres⟩ := live_of_user hp gu
      have pinv' := inv_pushTF heq pinv
      obtain ⟨hb, rfl⟩ := pushTF_eq heq
      have hbt : b ∉ (s.page p).tf := fun m => pinv.tf_not_allocated m hb
      have tna := fun x (m : x ∈ (s.page p).tf) => pinv.tf_not_allocated m
      have tlt := fun x (m : x ∈ (s.page p).tf) => pres ▸ pinv.tf_lt m
      have hblt : b < c.blocks := pres ▸ pinv.allocated_lt hb
      have er := fun x => pinv.mem_erase_allocated (b := b) (x := x)
      have dc := drop_afterIdx_cons_self b (s.page p).tf
      have dn := fun a (h : a ≠ b) => drop_afterIdx_cons (s.page p).tf h
      have hmode : s.holder p = none → s.mode p = .abandoned ∨ s.mode p = .mapped := by
        intro h0
        cases hm : s.mode p with
        | dead => exact absurd hm nd
        | theap u => have := hp.theapHolder u hm; simp_all
        | claimed => have := hp.claimedHolder hm; simp_all
        | abandoned => simp
        | mapped => simp
      have ha := inv.ownAcc
      refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · step_simp; grind [hp.userView b t gu]
      · unpack hp
        cases hh : s.holder p <;>
          constructor <;> (try step_simp) <;> (try simp only [hh, Option.isNone_none,
            Option.isNone_some, ite_true]) <;> grind
      · intro t' p'; step_simp; split <;> (try step_simp) <;> grind
    · cases h
  · cases h

theorem step_use {t : Tid} {p : PageId} {b : Nat} (inv : Inv c s)
    (h : step c ord s (.use t p b) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i gu; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_user hp gu
    have hb := (hp.userAlloc b t gu).1
    have hbt : b ∉ (s.page p).tf := fun m => pinv.tf_not_allocated m hb
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · step_simp; exact (hp.userView b t gu).1
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_handoff {t u : Tid} {p : PageId} {b : Nat} (inv : Inv c s)
    (h : step c ord s (.handoff t u p b) = some o) : o.race = false ∧ Inv c o.s := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gu, gt⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨rfl, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_find {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.find t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hA : (ord .findClear).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gt, gp, gb⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨by step_simp, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_claim {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.claim t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hA : (ord .claim).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i gp
    have hp := inv.page p
    have ha := inv.ownAcc
    have hc := hp.claimerHdr t (Or.inl gp)
    split at h
    · rename_i hn; cases h
      simp only [Option.isNone_iff_eq_none] at hn
      have hm := ((inv.page p).claimer t (Or.inl gp)).2.1
      obtain ⟨pinv, pres⟩ := (inv.page p).live (by rw [hm]; simp)
      have tlt := fun x (m : x ∈ (s.page p).tf) => pres ▸ pinv.tf_lt m
      have tna := fun x (m : x ∈ (s.page p).tf) => pinv.tf_not_allocated m
      refine ⟨by step_simp; grind, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · rename_i hn; cases h
      refine ⟨by step_simp; grind, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
  · cases h

theorem step_rearm {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.rearm t p) = some o) : o.race = false ∧ Inv c o.s := by
  have hR : (ord .rearm).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i gp; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨by step_simp, Inv.of_step p inv ?_ (by frame_tac) ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

/-! ## The whole model -/

/-- **Every step keeps the invariant and does not race.** -/
theorem step_preserves (hs : Sufficient ord) (inv : Inv c s) {a : Act}
    (h : step c ord s a = some o) : o.race = false ∧ Inv c o.s := by
  cases a with
  | init t p => exact step_init hs inv h
  | release t p => exact step_release hs inv h
  | alloc t p => exact step_alloc inv h
  | freeLocal t p b => exact step_freeLocal inv h
  | collect t p => exact step_collect hs inv h
  | collectPartly t p => exact step_collectPartly inv h
  | moveLocal t p => exact step_moveLocal inv h
  | extend t p n => exact step_extend inv h
  | abandon t p => exact step_abandon inv h
  | map t p => exact step_map hs inv h
  | unmap t p => exact step_unmap hs inv h
  | reclaim t p => exact step_reclaim inv h
  | unown t p => exact step_unown hs inv h
  | push t p b => exact step_push hs inv h
  | use t p b => exact step_use inv h
  | handoff t u p b => exact step_handoff inv h
  | find t p => exact step_find hs inv h
  | claim t p => exact step_claim hs inv h
  | rearm t p => exact step_rearm hs inv h

theorem inv_init (c : Cfg) : Inv c State.init := by
  refine ⟨fun p => ?_, fun _ _ => rfl⟩
  constructor <;> simp [State.init, Claiming]

/-- The states the model can reach. -/
inductive Reachable (c : Cfg) (ord : Orders) : State → Prop
  | init : Reachable c ord State.init
  | step {s : State} {o : Out} {a : Act} :
      Reachable c ord s → step c ord s a = some o → Reachable c ord o.s

theorem reachable_inv (hs : Sufficient ord) (h : Reachable c ord s) : Inv c s := by
  induction h with
  | init => exact inv_init c
  | step _ hst ih => exact (step_preserves hs ih hst).2

/-- **No reachable step races**, with any orderings at least `requiredOrders`. -/
theorem reachable_raceFree (hs : Sufficient ord) (h : Reachable c ord s) {a : Act}
    (hst : step c ord s a = some o) : o.race = false :=
  (step_preserves hs (reachable_inv hs h) hst).1

theorem requiredOrders_sufficient : Sufficient requiredOrders := by
  intro x; cases x <;> simp [requiredOrders]

/-- mimalloc 3.3.2's orderings are enough. -/
theorem mimallocOrders_sufficient : Sufficient mimallocOrders := by
  intro x; cases x <;> simp [requiredOrders, mimallocOrders, Ord.acqRel, Ord.acquire, Ord.release]

end Rimalloc.Model
