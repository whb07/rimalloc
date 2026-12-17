import Rimalloc.Explore
import Rimalloc.Model.Access

/-!
# The page field rules, broken on purpose

`lake exe explore --access-only` runs versions of the L2 step function that
break one rule of `Model/Access.lean` and requires the explorer to catch each,
which shows the model can see these bugs:

* a remote free that reads a held field, as if it held the page;
* `extend` writing the header while the page is published;
* a release while a block of the page is still in use.
-/

namespace Rimalloc.Explore.Access

open Rimalloc.Model
open Rimalloc.Explore (Inst StepFn coreSys expectCaught)

/-- A remote free also reads the page's held fields (`used`, the queue links). -/
def pushReadsHeld : StepFn := fun c ord s a =>
  match a with
  | .push t p _ => (step c ord s a).map fun o => o.check t (.fields p)
  | _ => step c ord s a

/-- `extend` also writes the page header, as if setting the page up again. -/
def extendWritesFixed : StepFn := fun c ord s a =>
  match a with
  | .extend t p _ => (step c ord s a).map fun o => o.touch t (.hdr p)
  | _ => step c ord s a

/-- A release ignores blocks still in use. -/
def releaseInUse : StepFn := fun c ord s a =>
  match a with
  | .release _ p =>
    let s' := { s with page := upd s.page p { s.page p with used := 0 } }
    (step c ord s' a).map fun o => { o with s := { o.s with page := upd o.s.page p (s.page p) } }
  | _ => step c ord s a

def main : IO Bool := do
  -- Two threads, one page of two blocks: a remote free needs a second thread.
  let inst : Inst := { threads := 2, pages := 1, blocks := 2, slices := 1 }
  IO.println "page field rules, broken on purpose (2 threads, 1 page, 2 blocks):"
  let mut ok := true
  for (name, f) in [("a remote free reads a held field", pushReadsHeld),
                    ("extend writes the header of a published page", extendWritesFixed),
                    ("release with a block in use", releaseInUse)] do
    ok := (← expectCaught (coreSys inst f mimallocOrders) name) && ok
  return ok

end Rimalloc.Explore.Access
