import Rimalloc.Explore
import Rimalloc.CommitExplore

/-! The `lake exe explore` entry point, kept apart so other tools can import
`Rimalloc.Explore`. `--commit-only` explores only the commit model
(`Rimalloc.CommitExplore`); otherwise the page protocol and heap parts run as
`Rimalloc.Explore.main` describes, followed by the commit model unless
`--core-only` or `--heap-only` is given. -/

def main (args : List String) : IO UInt32 := do
  if args.contains "--commit-only" then
    return if (← Rimalloc.Explore.Commit.main) then 0 else 1
  let code ← Rimalloc.Explore.main args
  if args.contains "--core-only" || args.contains "--heap-only" then return code
  let ok ← Rimalloc.Explore.Commit.main
  return if code == 0 && ok then 0 else 1
