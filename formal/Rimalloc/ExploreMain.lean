import Rimalloc.Explore
import Rimalloc.CommitExplore
import Rimalloc.BitmapExplore
import Rimalloc.LifecycleExplore

/-! The `lake exe explore` entry point, kept apart so other tools can import
`Rimalloc.Explore`. `--commit-only`, `--bitmap-only` and `--lifecycle-only`
explore only the commit, bitmap or page-queue model (`Rimalloc.CommitExplore`,
`BitmapExplore`, `LifecycleExplore`). Otherwise the page protocol and heap
parts run as `Rimalloc.Explore.main` describes, followed by those three models
unless `--core-only` or `--heap-only` is given. -/

def main (args : List String) : IO UInt32 := do
  if args.contains "--commit-only" then
    return if (← Rimalloc.Explore.Commit.main) then 0 else 1
  if args.contains "--bitmap-only" then
    return if (← Rimalloc.Explore.Bitmap.main) then 0 else 1
  if args.contains "--lifecycle-only" then
    return if (← Rimalloc.Explore.Lifecycle.main) then 0 else 1
  let code ← Rimalloc.Explore.main args
  if args.contains "--core-only" || args.contains "--heap-only" then return code
  let ok ← Rimalloc.Explore.Commit.main
  let ok' ← Rimalloc.Explore.Bitmap.main
  let ok'' ← Rimalloc.Explore.Lifecycle.main
  return if code == 0 && ok && ok' && ok'' then 0 else 1
