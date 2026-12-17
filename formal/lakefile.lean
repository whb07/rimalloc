import Lake
open Lake DSL

package rimalloc where
  leanOptions := #[⟨`autoImplicit, false⟩]

@[default_target]
lean_lib Rimalloc

lean_exe explore where
  root := `Rimalloc.ExploreMain

lean_exe replay where
  root := `Rimalloc.ReplayMain

lean_exe tables where
  root := `Rimalloc.TablesMain
