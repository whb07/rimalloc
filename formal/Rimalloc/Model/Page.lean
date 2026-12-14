/-!
# L1: one page and its free lists

A mimalloc page holds `reserved` blocks of one size. Blocks are numbered
`0 .. reserved-1`; their addresses come from the page geometry (see
`Rimalloc.Proofs.Refine`). Only the first `capacity` blocks have been handed
to the free lists so far: mimalloc extends the free list lazily
(`mi_page_extend_free`, `src/page.c`).

Every block below `capacity` is in exactly one place:

* `free`: the list allocation pops from (`page->free`);
* `localFree`: blocks freed by the owning thread (`page->local_free`);
* `tf`: blocks freed by other threads, the list part of the atomic
  `page->xthread_free` word, head first;
* `allocated`: blocks the program holds. This list is ghost state: the C
  code does not keep it, it only counts it in `used`.

`used` counts the allocated blocks *and* the ones on `tf`: a remote free does
not touch `used`, the owner subtracts when it collects `tf`
(`mi_page_thread_collect_to_local`).

The operations below are the owner's operations, as pure functions that
return `none` when their guard fails. They do not say who may run them; that
is the job of the concurrent model (`Rimalloc.Model.Protocol`).
-/

namespace Rimalloc.Model

/-- The data of one page. -/
structure Page where
  reserved : Nat
  capacity : Nat
  free : List Nat
  localFree : List Nat
  tf : List Nat
  allocated : List Nat
  used : Nat
  deriving DecidableEq, Repr, Hashable

namespace Page

/-- A fresh page with no block handed out yet (`mi_page_init`). -/
def empty (reserved : Nat) : Page :=
  { reserved, capacity := 0, free := [], localFree := [], tf := [],
    allocated := [], used := 0 }

/-- All blocks of the page, in whichever list they are. -/
def blocks (p : Page) : List Nat := p.free ++ p.localFree ++ p.tf ++ p.allocated

/-- Pop the head of `free` (`_mi_page_malloc`). -/
def alloc (p : Page) : Option (Nat × Page) :=
  match p.free with
  | [] => none
  | b :: rest => some (b, { p with free := rest, allocated := b :: p.allocated,
                                   used := p.used + 1 })

/-- The owner frees block `b` onto `localFree` (`mi_free_block_local`). -/
def freeLocal (b : Nat) (p : Page) : Option Page :=
  if b ∈ p.allocated then
    some { p with localFree := b :: p.localFree, allocated := p.allocated.erase b,
                  used := p.used - 1 }
  else none

/-- Another thread frees block `b`: push it on `tf` (`mi_free_block_mt`). -/
def pushTF (b : Nat) (p : Page) : Option Page :=
  if b ∈ p.allocated then
    some { p with tf := b :: p.tf, allocated := p.allocated.erase b }
  else none

/-- The owner collects `tf` from position `n` on: blocks `tf.drop n` move to
`localFree` and `tf.take n` stays. `n = 0` is the full, atomic collection
(`mi_page_thread_free_collect`). `_mi_page_free_collect_partly` collects
below the block the thread pushed itself: other threads may have pushed on
top of it, so that is `n = 1 +` its position (`Model.afterIdx`). -/
def collectFrom (n : Nat) (p : Page) : Page :=
  { p with tf := p.tf.take n, localFree := p.tf.drop n ++ p.localFree,
           used := p.used - (p.tf.drop n).length }

/-- Move `localFree` in front of `free` (`_mi_page_free_collect`). -/
def moveLocal (p : Page) : Page :=
  { p with free := p.localFree ++ p.free, localFree := [] }

/-- Hand `n` more blocks to `free` (`mi_page_extend_free`). -/
def extend (n : Nat) (p : Page) : Option Page :=
  if p.capacity + n ≤ p.reserved then
    some { p with free := p.free ++ List.range' p.capacity n, capacity := p.capacity + n }
  else none

/-- The block-partition invariant. -/
structure Inv (p : Page) : Prop where
  /-- Each block below `capacity` is in exactly one list, and no other block
  is in any list. -/
  part : ∀ i, p.blocks.count i = if i < p.capacity then 1 else 0
  /-- `used` counts allocated blocks and the blocks waiting on `tf`. -/
  used : p.used = p.allocated.length + p.tf.length
  cap : p.capacity ≤ p.reserved

end Page
end Rimalloc.Model
