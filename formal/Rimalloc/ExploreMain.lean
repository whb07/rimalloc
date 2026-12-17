import Rimalloc.Explore

/-! The `lake exe explore` entry point, kept apart so other tools can import
`Rimalloc.Explore`. -/

def main (args : List String) : IO UInt32 := Rimalloc.Explore.main args
