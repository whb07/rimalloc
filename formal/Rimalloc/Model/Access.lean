import Rimalloc.Model.Protocol

/-!
# Who may touch which page field

rimalloc's page metadata (`Page`, `core/src/allocator/page/model.rs`) has three kinds
of field, and the Rust page kernel gives each its own access rule:

* **fixed** (`reserved`, `start`, `block_size`, `keys`, `heap`, `memid`):
  written while the page is set up or released, and otherwise only read, by
  any thread holding a reference to the page. Model location: `.hdr p`.
* **atomic** (`xthread_id`, `xthread_free`): any thread, with atomic
  operations. Model: the thread-id word's writes (`.xw p k`) and
  `xthread_free`'s read-modify-writes (`Out.rmwTf`).
* **held** (`free`, `used`, `capacity`, `retire_expire`, `free_is_zero`,
  `local_free`, `theap`, `next`, `prev`, `slice_committed`): only the page's
  holder (its owner, a claimer, or a thread that took it through a free).
  Model location: `.fields p`.

`Proofs/Access.lean` proves the L2 model (`Model/Protocol.lean`) keeps these
rules, and `reachable_raceFree` that the accesses never race. Together they are
what lets the Rust kernel share `&Page` between threads and hand the held
fields only to capabilities that hold the page.
-/

namespace Rimalloc.Model.Access

open Rimalloc.Model

/-- A field of rimalloc's `Page`. -/
inductive Field
  | reserved | start | blockSize | keys | heap | memid
  | xthreadId | xthreadFree
  | free | used | capacity | retireExpire | freeIsZero | localFree | theap | next | prev
  | sliceCommitted
  deriving DecidableEq, Repr

inductive Class
  | fixed | atomic | held
  deriving DecidableEq, Repr

def Field.cls : Field → Class
  | .reserved | .start | .blockSize | .keys | .heap | .memid => .fixed
  | .xthreadId | .xthreadFree => .atomic
  | .free | .used | .capacity | .retireExpire | .freeIsZero | .localFree | .theap | .next
  | .prev | .sliceCommitted => .held

/-- The model location a plain field lives in (atomics have none). -/
def Field.loc (f : Field) (p : PageId) : Option Loc :=
  match f.cls with
  | .fixed => some (.hdr p)
  | .held => some (.fields p)
  | .atomic => none

/-- The thread taking a step. -/
def actor : Act → Tid
  | .init t .. | .release t _ | .alloc t .. | .markInterior t .. | .clearInterior t _
  | .freeLocal t .. | .collect t _ | .collectPartly t _ | .moveLocal t _ | .extend t .. | .abandon t _
  | .map t _ | .unmap t _ | .reclaim t _ | .unown t _ | .push t .. | .use t .. | .handoff t .. | .find t _
  | .claim t _ | .rearm t _ => t

/-- The steps that touch their page's held fields (`.fields p`). -/
def touchesHeld : Act → Bool
  | .init .. | .release .. | .alloc .. | .freeLocal .. | .collect .. | .collectPartly ..
  | .moveLocal .. | .extend .. | .abandon .. | .map .. | .unmap .. | .reclaim .. | .unown .. => true
  | _ => false

/-- The steps that write their page's header (`.hdr p`): setting the page up and
releasing it. -/
def writesFixed : Act → Bool
  | .init .. | .release .. => true
  | _ => false

end Rimalloc.Model.Access
