import Rimalloc.Spec.Tables

/-- `lake exe tables [path]`: write the spec tables to `path`, or print them. -/
def main (args : List String) : IO UInt32 := do
  let text := String.intercalate "\n" Rimalloc.Spec.Tables.all ++ "\n"
  match args with
  | [path] => IO.FS.writeFile path text; return 0
  | [] => IO.print text; return 0
  | _ => IO.eprintln "usage: lake exe tables [path]"; return 2
