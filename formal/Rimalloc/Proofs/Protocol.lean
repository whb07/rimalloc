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

/-- The page part of the invariant: every page's invariant and `ownAcc`. -/
structure PInv (c : Cfg) (s : State) : Prop where
  page : ∀ p, PageInv c s p
  ownAcc : ∀ t p, s.view t (.acc t p) = true

theorem Inv.of_step {c : Cfg} {s s' : State} (p : PageId) (inv : Inv c s)
    (hp : PageInv c s' p) (hf : ∀ q, q ≠ p → Frame s s' q)
    (ha : ∀ t p, s'.view t (.acc t p) = true) : PInv c s' :=
  ⟨fun q => if h : q = p then h ▸ hp else (hf q h).pageInv (inv.page q), ha⟩

/-- Everything a step does, in terms of the state before it. -/
macro "step_simp" : tactic => `(tactic| simp only [Out.map_s, Out.map_race,
  Out.touch_race, Out.touch_view, Out.touch_msgTf, Out.touch_msgBit, Out.touch_msgSlice,
  Out.touch_page, Out.touch_mode, Out.touch_holder, Out.touch_bit, Out.touch_pc,
  Out.touch_anchor, Out.touch_user,
  Out.touchAll_race, Out.touchAll_view, Out.touchAll_msgTf, Out.touchAll_msgBit,
  Out.touchAll_msgSlice, Out.touchAll_page, Out.touchAll_mode, Out.touchAll_holder,
  Out.touchAll_bit, Out.touchAll_pc, Out.touchAll_anchor, Out.touchAll_user,
  Out.checkAll_s, Out.checkAll_race, Out.check_s, Out.check_race,
  Out.rmwTf_race, Out.rmwTf_view, Out.rmwTf_msgTf, Out.rmwTf_msgBit, Out.rmwTf_msgSlice,
  Out.rmwTf_page, Out.rmwTf_mode, Out.rmwTf_holder, Out.rmwTf_bit, Out.rmwTf_pc,
  Out.rmwTf_anchor, Out.rmwTf_user,
  Out.rmwBit_race, Out.rmwBit_view, Out.rmwBit_msgBit, Out.rmwBit_msgTf, Out.rmwBit_msgSlice,
  Out.rmwBit_page, Out.rmwBit_mode, Out.rmwBit_holder, Out.rmwBit_bit, Out.rmwBit_pc,
  Out.rmwBit_anchor, Out.rmwBit_user,
  Out.rmwSlices_race, Out.rmwSlices_view, Out.rmwSlices_msgSlice, Out.rmwSlices_msgTf,
  Out.rmwSlices_msgBit, Out.rmwSlices_page, Out.rmwSlices_mode, Out.rmwSlices_holder,
  Out.rmwSlices_bit, Out.rmwSlices_pc, Out.rmwSlices_anchor, Out.rmwSlices_user,
  Out.rmwSlices_born, Out.rmwSlices_area, Out.rmwSlices_bsize, Out.rmwSlices_sliceOwner,
  Out.rmwSlices_lastOcc, Out.rmwSlices_prior,
  Out.touch_born, Out.touch_area, Out.touch_bsize, Out.touch_sliceOwner, Out.touch_lastOcc,
  Out.touch_prior, Out.touchAll_born, Out.touchAll_area, Out.touchAll_bsize,
  Out.touchAll_sliceOwner, Out.touchAll_lastOcc, Out.touchAll_prior,
  Out.rmwTf_born, Out.rmwTf_area, Out.rmwTf_bsize, Out.rmwTf_sliceOwner, Out.rmwTf_lastOcc,
  Out.rmwTf_prior, Out.rmwBit_born, Out.rmwBit_area, Out.rmwBit_bsize, Out.rmwBit_sliceOwner,
  Out.rmwBit_lastOcc, Out.rmwBit_prior,
  Page.collectFrom_free, Page.collectFrom_localFree, Page.collectFrom_tf,
  Page.collectFrom_allocated, Page.collectFrom_capacity, Page.collectFrom_reserved,
  Page.moveLocal_free, Page.moveLocal_localFree, Page.moveLocal_tf, Page.moveLocal_allocated,
  Page.moveLocal_capacity, Page.moveLocal_reserved, List.take_zero, List.drop_zero,
  Loc.blk.injEq, Loc.acc.injEq, Loc.fields.injEq, Loc.hdr.injEq, reduceCtorEq,
  Pc.claiming.injEq, Pc.rearm.injEq, Mode.theap.injEq, Option.some.injEq, exists_eq_right,
  exists_eq_left, Nat.one_mul, decide_true, decide_false, and_self, and_false, false_and, exists_false, List.not_mem_nil, false_or, or_false,
  ↓reduceIte, ite_true, ite_false, true_and, and_true, not_true_eq_false, not_false_eq_true,
  xsimp, Out.acqView_apply, upd_apply, ite_app, View.join_apply, Claiming, BitCov,
  pageLocs, accLocs, blkLocs, List.mem_cons, List.mem_map, List.mem_append, List.mem_range,
  List.any_cons, List.any_nil, List.any_map, List.any_eq_false, Bool.or_false,
  Bool.false_or, Bool.not_eq_true', Bool.not_eq_false', Bool.or_eq_false_iff, ne_eq])

set_option hygiene false in
macro "unpack" h:ident : tactic => `(tactic| (
  obtain ⟨live, deadHolder, bitMapped, theapHolder, claimedHolder, holderLt, claimer,
      claimerUnique, waitEnds, userAlloc, allocUser, notStranded, anchor, anchorMode, ownFields,
      ownBlocks,
      tfBlocks, freeFields, freeBlocks, anchorBlocks, userView, claimerHdr, claimerBit, bitHdr,
      accHeld, accFree, unborn, geom, adjIn⟩ := $h
  simp only [Claiming, BitCov] at *))

variable {c : Cfg} {ord : Orders} {s : State} {o : Out}

set_option maxHeartbeats 1000000 in
/-- A step of the page protocol leaves every other page alone. -/
theorem step_frame {a : Act} (h : step c ord s a = some o) {q : PageId} (hq : q ≠ a.page) :
    Frame s o.s q := by
  cases a <;> simp only [Act.page] at hq <;> simp only [step] at h <;> (repeat' split at h) <;>
    first
      | (cases h; done)
      | (cases h
         constructor <;> intros <;> step_simp <;>
           first | rfl | assumption | (simp only [hq, ↓reduceIte]; rfl) | grind [Loc.page])

/-! ## The actions -/

theorem step_abandon {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.abandon t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
    refine ⟨by step_simp; exact ((inv.page p).ownFields t gh).1,
      Inv.of_step p inv ?_ hfr (by intro t' p'; step_simp; simp [inv.ownAcc])⟩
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

theorem step_init {t : Tid} {p : PageId} {st n bs bo : Nat} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.init t p st n bs bo) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hA : (ord .pageAlloc).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gt, gb, gn, gs, gbs, gfit, gfree⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨gm, gpr, gfresh⟩ := hp.unborn gb
    simp only [List.all_eq_true, beq_iff_eq] at gfree
    have hprior : ∀ q ∈ (sliceRange st n).filterMap s.lastOcc, ∀ l ∈ locs c q,
        ∃ j ∈ sliceRange st n, s.msgSlice j l = true := by
      intro q hq l hl
      obtain ⟨j, hj, hlo⟩ := List.mem_filterMap.1 hq
      exact ⟨j, hj, ((inv.slice j).free (gfree j hj) q hlo).2 l hl⟩
    have gfH : ∀ u, s.view u (.hdr p) = true := fun u => gfresh u _ (by simp [locs, pageLocs])
    have gfF : ∀ u, s.view u (.fields p) = true := fun u => gfresh u _ (by simp [locs, pageLocs])
    have gfB : ∀ u, ∀ i < c.blocks, s.view u (.blk p i) = true :=
      fun u i hi => gfresh u _ (by simp [locs, pageLocs, hi])
    have gfA : ∀ u, ∀ v < c.threads, s.view u (.acc v p) = true :=
      fun u v hv => gfresh u _ (by simp [locs, accLocs, hv])
    have ie := inv_empty c.blocks
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp
      simp only [hA, ↓reduceIte, Bool.or_eq_true, List.any_eq_true]
      refine ⟨fun l hl hf => ?_, by simp [gfH], by simp [gfF], fun i hi => by simp [gfB _ i hi]⟩
      obtain ⟨q, hq, hl⟩ := List.mem_flatMap.1 hl
      obtain ⟨j, hj, hm⟩ := hprior q hq l hl
      simp only [Bool.or_eq_false_iff, List.any_eq_false, Bool.not_eq_true] at hf
      rw [hf.2 j hj] at hm; cases hm
    · unpack hp
      constructor <;> (try step_simp) <;> grind [Page.empty]
    · intro t' p'; step_simp; grind
  · cases h

theorem step_release {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.release t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gu⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
    have ⟨ha0, ht0⟩ := pinv.used_zero gu
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; exact hp.ownFields t gh
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_alloc {t : Tid} {p : PageId} (inv : Inv c s)
    {size align adj : Nat} (h : step c ord s (.alloc t p size align adj) = some o) :
    o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i b pg heq
    split at h
    · rename_i g; obtain ⟨gh, -, gadj, -, greg⟩ := g
      cases h
      have hp := inv.page p
      obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
      have pinv' := inv_alloc heq pinv
      obtain ⟨hb, rfl⟩ := alloc_eq heq
      have hbt : b ∉ (s.page p).tf := fun m => pinv.free_not_tf hb m
      have hba : b ∉ (s.page p).allocated := fun m => pinv.free_not_allocated hb m
      have hblt : b < c.blocks := pres ▸ pinv.free_lt hb
      have ha := inv.ownAcc
      refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
      · step_simp; exact ⟨(hp.ownFields t gh).1, hp.ownBlocks t gh b hblt hba hbt⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

/-- Setting the interior flag after an over-aligned allocation touches only
the thread-id word. -/
theorem step_markInterior {t : Tid} {p : PageId} {b : Nat} (inv : Inv c s)
    (h : step c ord s (.markInterior t p b) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gu, -⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨by step_simp; exact (hp.userView b t gu).2, Inv.of_step p inv ?_ hfr ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_clearInterior {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.clearInterior t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, -⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨by step_simp; exact (hp.ownFields t gh).2, Inv.of_step p inv ?_ hfr ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_freeLocal {t : Tid} {p : PageId} {b k : Nat} (inv : Inv c s)
    (gh : s.holder p = some t) (h : step c ord s (.freeLocal t p b k) = some o) :
    o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gu, -⟩ := g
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
      refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
      · step_simp; exact ⟨(hp.userView b t gu).1, (hp.ownFields t gh).1⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

theorem step_collect {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.collect t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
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
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; unpack hp; grind
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_collectPartly {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.collectPartly t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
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
      refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
      · step_simp; unpack hp; grind
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · cases h
  · cases h

theorem step_moveLocal {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.moveLocal t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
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
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; unpack hp; grind
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_extend {t : Tid} {p : PageId} {n : Nat} (inv : Inv c s)
    (h : step c ord s (.extend t p n) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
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
      refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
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
    (h : step c ord s (.map t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hR : (ord .mapSet).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; exact (hp.ownFields t gh).1
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_unmap {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.unmap t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hA : (ord .unmapClear).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gb⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; grind [(hp.ownFields t gh).1]
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_reclaim {t : Tid} {p : PageId} (inv : Inv c s)
    (h : step c ord s (.reclaim t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; exact (hp.ownFields t gh).1
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_unown {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.unown t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hR : (ord .unown).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gu⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_holder hp gh
    have hne := pinv.allocated_ne_nil gu
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; grind [hp.ownFields t gh]
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

set_option maxHeartbeats 1000000 in
theorem step_push {t : Tid} {p : PageId} {b : Nat} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.push t p b) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hA : (ord .push).acq = true := hs.acq rfl
  have hR : (ord .push).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gu, -⟩ := g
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
      refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
      · step_simp; grind [hp.userView b t gu]
      · unpack hp
        cases hh : s.holder p <;>
          constructor <;> (try step_simp) <;> (try simp only [hh, Option.isNone_none,
            Option.isNone_some, ite_true]) <;> grind
      · intro t' p'; step_simp; split <;> (try step_simp) <;> grind
    · cases h
  · cases h

theorem step_use {t : Tid} {p : PageId} {b : Nat} (inv : Inv c s)
    (h : step c ord s (.use t p b) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gu, -⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, pres⟩ := live_of_user hp gu
    have hb := (hp.userAlloc b t gu).1
    have hbt : b ∉ (s.page p).tf := fun m => pinv.tf_not_allocated m hb
    have ha := inv.ownAcc
    refine ⟨?_, Inv.of_step p inv ?_ hfr ?_⟩
    · step_simp; exact (hp.userView b t gu).1
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_handoff {t u : Tid} {p : PageId} {b : Nat} (inv : Inv c s)
    (h : step c ord s (.handoff t u p b) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gu, -, gt⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨rfl, Inv.of_step p inv ?_ hfr ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_find {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.find t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hA : (ord .findClear).acq = true := hs.acq rfl
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gt, gp, gb⟩ := g; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨by step_simp, Inv.of_step p inv ?_ hfr ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

theorem step_claim {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.claim t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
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
      refine ⟨by step_simp; grind, Inv.of_step p inv ?_ hfr ?_⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
    · rename_i hn; cases h
      refine ⟨by step_simp; grind, Inv.of_step p inv ?_ hfr ?_⟩
      · unpack hp
        constructor <;> (try step_simp) <;> grind
      · intro t' p'; step_simp; grind
  · cases h

theorem step_rearm {t : Tid} {p : PageId} (hs : Sufficient ord) (inv : Inv c s)
    (h : step c ord s (.rearm t p) = some o) : o.race = false ∧ PInv c o.s := by
  have hfr := fun q (hq : q ≠ p) => step_frame h hq
  have hR : (ord .rearm).rel = true := hs.rel rfl
  simp only [step] at h
  split at h
  · rename_i gp; cases h
    have hp := inv.page p
    have ha := inv.ownAcc
    refine ⟨by step_simp, Inv.of_step p inv ?_ hfr ?_⟩
    · unpack hp
      constructor <;> (try step_simp) <;> grind
    · intro t' p'; step_simp; grind
  · cases h

/-- No step of the page protocol but `init` brings a dead page to life. -/
theorem step_dead (inv : Inv c s) {a : Act} (h : step c ord s a = some o)
    (hi : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) {p : PageId} (hd : s.mode p = .dead) :
    o.s.mode p = .dead := by
  by_cases hp : p = a.page
  · have pi := inv.page p
    have dh := pi.deadHolder hd
    have ua := pi.userAlloc
    have cl := pi.claimer
    have bm := pi.bitMapped
    simp only [Claiming] at cl
    subst hp
    cases a <;> simp only [Act.page] at * <;> simp only [step] at h <;> (repeat' split at h) <;>
      first
        | (cases h; done)
        | exact absurd rfl (hi _ _ _ _ _ _)
        | (cases h; (try step_simp) <;> grind)
  · rw [(step_frame h hp).mode]; exact hd

/-- A step other than `init` acts on a live page. -/
theorem step_live (inv : Inv c s) {a : Act} (h : step c ord s a = some o)
    (hi : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) : s.mode a.page ≠ .dead := by
  intro hd
  have pi := inv.page a.page
  have dh := pi.deadHolder hd
  have ua := pi.userAlloc
  have cl := pi.claimer
  have bm := pi.bitMapped
  simp only [Claiming] at cl
  cases a <;> simp only [Act.page] at * <;> simp only [step] at h <;> (repeat' split at h) <;>
    first
      | (cases h; done)
      | exact absurd rfl (hi _ _ _ _ _ _)
      | (cases h; grind)
      | grind

macro "step_simp_all" : tactic => `(tactic| simp only [Out.map_s, Out.map_race,
  Out.touch_view, Out.touch_msgTf, Out.touch_msgBit, Out.touch_msgSlice,
  Out.touch_page, Out.touch_mode, Out.touch_holder, Out.touch_born, Out.touch_area,
  Out.touch_sliceOwner, Out.touch_lastOcc, Out.touchAll_view, Out.touchAll_msgTf,
  Out.touchAll_msgBit, Out.touchAll_msgSlice, Out.touchAll_page, Out.touchAll_mode,
  Out.touchAll_holder, Out.touchAll_born, Out.touchAll_area, Out.touchAll_sliceOwner,
  Out.touchAll_lastOcc, Out.checkAll_s, Out.check_s, Out.rmwSlices_view,
  Out.rmwSlices_msgSlice, Out.rmwSlices_page, Out.rmwSlices_mode, Out.rmwSlices_holder,
  Out.rmwSlices_born, Out.rmwSlices_area, Out.rmwSlices_sliceOwner, Out.rmwSlices_lastOcc,
  xsimp, upd_apply, ite_app] at *)

/-! ## The arena slices -/

theorem sliceRange_mono {st m n j : Nat} (h : j ∈ sliceRange st m) (hmn : m ≤ n) :
    j ∈ sliceRange st n := by
  simp only [sliceRange, List.mem_range'] at *
  obtain ⟨i, hi, rfl⟩ := h; exact ⟨i, by omega, rfl⟩

/-- A live page's registered slices are its own. -/
theorem reg_cover (inv : Inv c s) {q : PageId} {j : Nat} (hq : s.mode q ≠ .dead)
    (hj : j ∈ sliceRange (s.area q).1 (s.preg q)) : s.sliceOwner j = some q :=
  (inv.slice j).cover q hq (sliceRange_mono hj ((inv.page q).geom hq).2.2.2.2.2)

/-- Steps other than `init` and `release` keep the slices, the pages' ids
and geometry, and the page they act on alive. -/
theorem step_slice_fields (inv : Inv c s) {a : Act} (h : step c ord s a = some o)
    (hi : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) (hr : ∀ t p, a ≠ .release t p) :
    o.s.sliceOwner = s.sliceOwner ∧ o.s.lastOcc = s.lastOcc ∧ o.s.area = s.area ∧
    o.s.born = s.born ∧ o.s.mode a.page ≠ .dead ∧ o.s.pmap = s.pmap ∧ o.s.preg = s.preg := by
  have hl := step_live inv h hi
  cases a with
  | init t p st n bs bo => exact absurd rfl (hi t p st n bs bo)
  | release t p => exact absurd rfl (hr t p)
  | _ =>
    all_goals simp only [Act.page] at hl ⊢
    all_goals simp only [step] at h
    all_goals (repeat' split at h)
    all_goals first
      | (cases h; done)
      | (cases h; refine ⟨by step_simp, by step_simp, by step_simp, by step_simp, ?_,
           by step_simp, by step_simp⟩
         step_simp <;> simp_all)

/-- Steps other than `init` and `release` leave the slices alone: who holds
them, their last pages, the pages' geometry and ids, which pages are dead,
and what the slice messages say about dead pages. -/
theorem step_slice_facts (inv : Inv c s) {a : Act} (h : step c ord s a = some o)
    (hi : ∀ t p st n bs bo, a ≠ .init t p st n bs bo) (hr : ∀ t p, a ≠ .release t p) :
    o.s.sliceOwner = s.sliceOwner ∧ o.s.lastOcc = s.lastOcc ∧ o.s.area = s.area ∧
    o.s.born = s.born ∧ (∀ q, o.s.mode q = .dead ↔ s.mode q = .dead) ∧
    (∀ j l, s.mode l.page = .dead → s.msgSlice j l = true → o.s.msgSlice j l = true) ∧
    o.s.pmap = s.pmap ∧ o.s.preg = s.preg := by
  obtain ⟨h1, h2, h3, h4, h5, h6, h7⟩ := step_slice_fields inv h hi hr
  have hl := step_live inv h hi
  refine ⟨h1, h2, h3, h4, fun q => ⟨fun hq => ?_, step_dead inv h hi⟩, fun j l hd hm => ?_, h6, h7⟩
  · by_cases e : q = a.page
    · subst e; exact absurd hq h5
    · rw [← (step_frame h e).mode]; exact hq
  · have e : l.page ≠ a.page := fun e => hl (e ▸ hd)
    exact (step_frame h e).msgSlice j l rfl hm

/-- The slice invariant holds after a step other than `init` and `release`. -/
theorem slices_generic {s' : State} (inv : Inv c s) (hso : s'.sliceOwner = s.sliceOwner)
    (hlo : s'.lastOcc = s.lastOcc) (har : s'.area = s.area) (hbo : s'.born = s.born)
    (hd : ∀ q, s'.mode q = .dead ↔ s.mode q = .dead)
    (hm : ∀ j l, s.mode l.page = .dead → s.msgSlice j l = true → s'.msgSlice j l = true)
    (hpm : s'.pmap = s.pmap) (hpr : s'.preg = s.preg)
    (j : Nat) : SliceInv c s' j := by
  have si := inv.slice j
  refine ⟨fun p hp => ?_, fun p hp hj => ?_, fun q hq => ?_, fun hf q hq => ?_, fun q => ?_⟩
  · rw [hso] at hp
    obtain ⟨h1, h2, h3⟩ := si.owner p hp
    exact ⟨fun e => h1 ((hd p).1 e), har ▸ h2, hlo ▸ h3⟩
  · rw [hso]; exact si.cover p (fun e => hp ((hd p).2 e)) (har ▸ hj)
  · rw [hbo]; exact si.last q (hlo ▸ hq)
  · rw [hso] at hf; rw [hlo] at hq
    obtain ⟨h1, h2⟩ := si.free hf q hq
    refine ⟨(hd q).2 h1, fun l hl => hm j l ?_ (h2 l hl)⟩
    rw [mem_pageLocs hl]; exact h1
  · rw [hpm, hpr, har, si.reg q]
    exact and_congr_left' (not_congr (hd q).symm)

theorem slices_init (inv : Inv c s) {t : Tid} {p : PageId} {st n bs bo : Nat}
    (h : step c ord s (.init t p st n bs bo) = some o) (j : Nat) : SliceInv c o.s j := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gt, gb, gn, gs, gbs, gfit, gfree⟩ := g; cases h
    obtain ⟨gm, -, -⟩ := (inv.page p).unborn gb
    simp only [List.all_eq_true, beq_iff_eq] at gfree
    have si := inv.slice j
    have liveBorn : ∀ q, s.mode q ≠ .dead → q ≠ p := by
      intro q hq e; subst e; exact hq gm
    have lastBorn : ∀ q, s.lastOcc j = some q → q ≠ p := by
      intro q hq e; subst e; rw [si.last _ hq] at gb; cases gb
    refine ⟨fun q hq => ?_, fun q hq hj => ?_, fun q hq => ?_, fun hf q hq => ?_, fun q => ?_⟩
    rotate_left 4
    · step_simp
      by_cases hj : j ∈ sliceRange st (min n c.regSlices)
      · have hjn : j ∈ sliceRange st n := sliceRange_mono hj (Nat.min_le_left _ _)
        by_cases e : q = p
        · subst e; simp [hj]
        · have ne : p ≠ q := fun e' => e e'.symm
          simp only [hj, ↓reduceIte, Option.some.injEq, ne, false_iff, not_and, e]
          intro hq hjq
          have := reg_cover inv hq hjq
          rw [gfree j hjn] at this; cases this
      · by_cases e : q = p
        · subst e
          have : s.pmap j ≠ some q := fun e' => (((si.reg q).1 e').1 gm)
          simp [hj, this]
        · simp [hj, e, si.reg q]
    all_goals step_simp_all
    · by_cases hj : j ∈ sliceRange st n
      · simp only [hj, ↓reduceIte, Option.some.injEq] at hq; subst hq; simp [hj]
      · simp only [hj, ↓reduceIte] at hq ⊢
        obtain ⟨h1, h2, h3⟩ := si.owner q hq
        have := liveBorn q h1
        simp [this, h1, h2, h3]
    · by_cases e : q = p
      · subst e; simp_all []
      · have h1 : s.mode q ≠ .dead := by simpa [upd_apply, e] using hq
        have h2 : j ∈ sliceRange (s.area q).1 (s.area q).2 := by simpa [upd_apply, e] using hj
        have := si.cover q h1 h2
        have hj' : j ∉ sliceRange st n := fun m => by rw [gfree j m] at this; cases this
        simp [hj', this]
    · by_cases hj : j ∈ sliceRange st n
      · simp only [hj, ↓reduceIte, Option.some.injEq] at hq; subst hq; simp
      · simp only [hj, ↓reduceIte] at hq; simp [lastBorn q hq, si.last q hq]
    · by_cases hj : j ∈ sliceRange st n
      · simp [hj] at hf
      · simp only [hj, ↓reduceIte] at hf hq
        obtain ⟨h1, h2⟩ := si.free hf q hq
        have qp := lastBorn q hq
        refine ⟨by simp [qp, h1], fun l hl => ?_⟩
        have lp := mem_pageLocs hl
        have hl2 := h2 l hl
        have notp : l ∉ pageLocs c p := by
          intro m
          have := mem_pageLocs (List.mem_append_left _ m)
          exact qp (lp.symm.trans this)
        simp only [notp, ↓reduceIte]
        split <;> simp_all
  · cases h

/-- Unregistering a live page leaves the page map naming exactly the live
pages' registered slices. -/
theorem reg_release (inv : Inv c s) {p : PageId} (nd : s.mode p ≠ .dead) (j q : Nat) :
    ((if j ∈ sliceRange (s.area p).1 (s.preg p) then none else s.pmap j) = some q) ↔
      (upd s.mode p .dead q ≠ .dead ∧ j ∈ sliceRange (s.area q).1 (s.preg q)) := by
  by_cases hj : j ∈ sliceRange (s.area p).1 (s.preg p)
  · simp only [hj, ↓reduceIte, reduceCtorEq, false_iff, not_and, upd_apply]
    intro hq hjq
    split at hq
    · exact hq rfl
    · rename_i e
      have h1 := reg_cover inv hq hjq
      rw [reg_cover inv nd hj] at h1; cases h1; exact e rfl
  · simp only [hj, ↓reduceIte, (inv.slice j).reg q, upd_apply]
    by_cases e : q = p
    · subst e; simp [hj]
    · simp [e]

/-- Freeing a live page's slices (shared by `release` and `delDestroy`): once
the freeing thread has seen every location of `p`, the released slices' messages
carry all accesses to `p` and the page map unregisters `p`. -/
theorem slices_freePage (hs : Sufficient ord) (inv : Inv c s) {t : Tid} {p : PageId}
    {s' : State} (nd : s.mode p ≠ .dead)
    (seen : ∀ l ∈ locs c p, l = .fields p ∨ l = .hdr p ∨ s.view t l = true)
    (hupd : let js := sliceRange (s.area p).1 (s.area p).2
      let o := ((⟨s, false⟩ : Out).touchAll t [.fields p, .hdr p]).rmwSlices (ord .pageFree) t js
      s'.mode = upd o.s.mode p .dead ∧ s'.born = o.s.born ∧ s'.area = o.s.area ∧ s'.preg = o.s.preg ∧
      s'.sliceOwner = (fun j => if j ∈ js then none else o.s.sliceOwner j) ∧
      s'.lastOcc = o.s.lastOcc ∧ s'.msgSlice = o.s.msgSlice ∧
      s'.pmap = (fun j => if j ∈ sliceRange (s.area p).1 (s.preg p) then none else o.s.pmap j))
    (j : Nat) : SliceInv c s' j := by
  have hR : (ord .pageFree).rel = true := hs.rel rfl
  obtain ⟨hm', hb', ha', hpr', hso', hlo', hms', hpm'⟩ := hupd
  have si := inv.slice j
  refine ⟨fun q hq => ?_, fun q hq hj => ?_, fun q hq => ?_, fun hf q hq => ?_, fun q => ?_⟩
  rotate_left 4
  · rw [hpm', hm', ha', hpr']
    have := reg_release inv nd j q
    step_simp; simpa [upd_apply] using this
  all_goals (try simp only [hm', hb', ha', hpr', hso', hlo', hms', hpm'] at *)
  all_goals step_simp_all
  · split at hq
    · cases hq
    · rename_i hj
      obtain ⟨h1, h2, h3⟩ := si.owner q hq
      have qp : q ≠ p := by intro e; subst e; exact hj h2
      simp [qp, h1, h2, h3]
  · by_cases e : q = p
    · subst e; simp at hq
    · have h1 : s.mode q ≠ .dead := by simpa [upd_apply, e] using hq
      have := si.cover q h1 hj
      have hj' : j ∉ sliceRange (s.area p).1 (s.area p).2 := by
        intro m
        have hp' := si.cover p nd m
        rw [this] at hp'
        cases hp'; exact e rfl
      simp [hj', this]
  · exact si.last q hq
  · by_cases hj : j ∈ sliceRange (s.area p).1 (s.area p).2
    · have own := si.cover p nd hj
      have := (si.owner p own).2.2
      rw [this] at hq; cases hq
      refine ⟨by simp, fun l hl => ?_⟩
      simp only [hj, hR, true_and, ↓reduceIte]
      rcases seen l hl with rfl | rfl | e <;> simp_all
    · simp only [hj, ↓reduceIte] at hf
      obtain ⟨h1, h2⟩ := si.free hf q hq
      have qp : q ≠ p := by intro e; subst e; exact nd h1
      refine ⟨by simp [qp, h1], fun l hl => ?_⟩
      have lp := mem_pageLocs hl
      have hfp : l ≠ .fields p := by intro e; subst e; exact qp lp.symm
      have hhp : l ≠ .hdr p := by intro e; subst e; exact qp lp.symm
      simp [hj, hfp, hhp, h2 l hl]

theorem slices_release (hs : Sufficient ord) (inv : Inv c s) {t : Tid} {p : PageId}
    (h : step c ord s (.release t p) = some o) (j : Nat) : SliceInv c o.s j := by
  simp only [step] at h
  split at h
  · rename_i g; obtain ⟨gh, gm, gu⟩ := g; cases h
    have hp := inv.page p
    obtain ⟨nd, pinv, _⟩ := live_of_holder hp gh
    obtain ⟨ha0, ht0⟩ := pinv.used_zero gu
    -- the releasing thread has seen every location of the page
    have seen : ∀ l ∈ locs c p, l = .fields p ∨ l = .hdr p ∨ s.view t l = true := by
      intro l hl
      simp only [locs, pageLocs, accLocs, List.mem_append, List.mem_cons, List.mem_map,
        List.mem_range] at hl
      rcases hl with (rfl | rfl | ⟨b, hb, rfl⟩) | ⟨u, hu, rfl⟩
      · exact Or.inr (Or.inl rfl)
      · exact Or.inl rfl
      · exact Or.inr (Or.inr (hp.ownBlocks t gh b hb (by simp [ha0]) (by simp [ht0])))
      · rcases hp.accHeld t gh u hu with e | ⟨_, e⟩ | ⟨hm, _⟩ | ⟨w, _, hw, _⟩
        · exact Or.inr (Or.inr e)
        · exact absurd ht0 e
        · rcases gm with e | e <;> rw [e] at hm <;> cases hm
        · have := (hp.claimer w hw).2.1
          rcases gm with e | e <;> rw [e] at this <;> cases this
    exact slices_freePage hs inv nd seen (by step_simp) j
  · cases h

/-! ## The whole model -/

/-- **Every step keeps the invariant and does not race**, given that a local
free decided by `xthread_id` is taken by the page's holder (discharged from
`XPage` in `Rimalloc.Proofs.ThreadId` and `Rimalloc.Proofs.HeapThreadId`). -/
theorem step_preserves (hs : Sufficient ord) (inv : Inv c s) {a : Act}
    (hfl : ∀ t p b k, a = .freeLocal t p b k → s.holder p = some t)
    (h : step c ord s a = some o) : o.race = false ∧ Inv c o.s := by
  have pinv : o.race = false ∧ PInv c o.s := by
    cases a with
    | init t p st n bs bo => exact step_init hs inv h
    | release t p => exact step_release inv h
    | alloc t p size align adj => exact step_alloc inv h
    | markInterior t p b => exact step_markInterior inv h
    | clearInterior t p => exact step_clearInterior inv h
    | freeLocal t p b k => exact step_freeLocal inv (hfl t p b k rfl) h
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
  refine ⟨pinv.1, ⟨pinv.2.page, fun j => ?_, pinv.2.ownAcc⟩⟩
  by_cases hi : ∃ t p st n bs bo, a = .init t p st n bs bo
  · obtain ⟨t, p, st, n, bs, bo, rfl⟩ := hi; exact slices_init inv h j
  by_cases hr : ∃ t p, a = .release t p
  · obtain ⟨t, p, rfl⟩ := hr; exact slices_release hs inv h j
  obtain ⟨h1, h2, h3, h4, h5, h6, h7, h8⟩ := step_slice_facts inv h
    (fun t p st n bs bo e => hi ⟨t, p, st, n, bs, bo, e⟩) (fun t p e => hr ⟨t, p, e⟩)
  exact slices_generic inv h1 h2 h3 h4 h5 h6 h7 h8 j

theorem inv_init (c : Cfg) : Inv c State.init := by
  refine ⟨fun p => ?_, fun j => ?_, fun _ _ => rfl⟩
  · constructor <;> simp [State.init, Claiming, Page.empty]
  · constructor <;> simp [State.init]

/-- The states the model can reach. -/
inductive Reachable (c : Cfg) (ord : Orders) : State → Prop
  | init : Reachable c ord State.init
  | step {s : State} {o : Out} {a : Act} :
      Reachable c ord s → step c ord s a = some o → Reachable c ord o.s

theorem requiredOrders_sufficient : Sufficient requiredOrders := by
  intro x; cases x <;> simp [requiredOrders]

/-- mimalloc 3.3.2's orderings are enough. -/
theorem mimallocOrders_sufficient : Sufficient mimallocOrders := by
  intro x; cases x <;> simp [requiredOrders, mimallocOrders, Ord.acqRel, Ord.acquire, Ord.release]

end Rimalloc.Model
