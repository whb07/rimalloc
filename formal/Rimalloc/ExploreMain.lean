import Rimalloc.Explore
import Rimalloc.CommitExplore
import Rimalloc.BitmapExplore
import Rimalloc.LifecycleExplore
import Rimalloc.AccessExplore

/-! The `lake exe explore` entry point, kept apart so other tools can import
`Rimalloc.Explore`. `--commit-only`, `--bitmap-only`, `--lifecycle-only` and
`--access-only` explore only the commit, bitmap, page-queue or page-field-rule
part (`Rimalloc.CommitExplore`, `BitmapExplore`, `LifecycleExplore`,
`AccessExplore`). Otherwise the page protocol and heap parts run as
`Rimalloc.Explore.main` describes, followed by those four unless `--core-only`
or `--heap-only` is given. -/

def main (args : List String) : IO UInt32 := do
  if args.contains "--commit-only" then
    return if (← Rimalloc.Explore.Commit.main) then 0 else 1
  if args.contains "--bitmap-only" then
    return if (← Rimalloc.Explore.Bitmap.main) then 0 else 1
  if args.contains "--lifecycle-only" then
    return if (← Rimalloc.Explore.Lifecycle.main) then 0 else 1
  if args.contains "--access-only" then
    return if (← Rimalloc.Explore.Access.main) then 0 else 1
  let code ← Rimalloc.Explore.main args
  if args.contains "--core-only" || args.contains "--heap-only" then return code
  let commit ← Rimalloc.Explore.Commit.main
  let bitmap ← Rimalloc.Explore.Bitmap.main
  let lifecycle ← Rimalloc.Explore.Lifecycle.main
  let access ← Rimalloc.Explore.Access.main
  return if code == 0 && commit && bitmap && lifecycle && access then 0 else 1
