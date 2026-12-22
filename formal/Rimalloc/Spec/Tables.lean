import Rimalloc.Spec.Arith

/-!
# Values of the proved arithmetic, for the Rust code to match

`lake exe tables <path>` writes these rows to `core/src/allocator/spec_tables.txt`,
and `core/src/allocator/spec_tables_tests.rs` checks rimalloc's functions give the
same values: every word count for the bins, edge cases and a fixed
pseudo-random sample for the rest. `scripts/check-formal.sh` fails when the
committed file is stale.
-/

namespace Rimalloc.Spec.Tables
open Rimalloc.Spec.Arith

def m64 : Nat := 2 ^ 64

/-- splitmix64, so the sample never changes unless the functions do. -/
def mix (z : Nat) : Nat :=
  let z := (z + 0x9E3779B97F4A7C15) % m64
  let z := ((z ^^^ (z >>> 30)) * 0xBF58476D1CE4E5B9) % m64
  let z := ((z ^^^ (z >>> 27)) * 0x94D049BB133111EB) % m64
  z ^^^ (z >>> 31)

def rnd (tag i : Nat) : Nat := mix (tag * 0x100000 + i)

/-- `bin <first word count> <bin>`, one row where the bin changes, through
`LARGE_MAX_OBJ_WORDS + 1`; `size <bin> <block size in bytes>`. -/
def bins : List String := Id.run do
  let mut out : Array String := #[]
  let mut prev : Option Nat := none
  for w in [0:largeMaxObjWords + 2] do
    let b := binOfWords w
    if prev != some b then
      out := out.push s!"bin {w} {b}"
      prev := some b
  return out.toList ++ (List.range (binHuge + 1)).map fun b => s!"size {b} {size b * intptrSize}"

def codecRow (x k0 k1 : Nat) : String :=
  let e := (encode (BitVec.ofNat 64 x) (BitVec.ofNat 64 k0) (BitVec.ofNat 64 k1)).toNat
  s!"codec {x} {k0} {k1} {e}"

/-- `codec <block address> <key 0> <key 1> <encoded>`. -/
def codec : List String :=
  let xs := [8, 16, 0x7fff_ffff_fff0, m64 - 8]
  let k0s := [0, 1, 63, 64, 65, 2 ^ 32 + 5, 2 ^ 63, m64 - 1]
  let k1s := [0, m64 - 1, 0x5555_5555_5555_5555]
  (xs.flatMap fun x => k0s.flatMap fun k0 => k1s.map fun k1 => codecRow x k0 k1) ++
    (List.range 64).map fun i => codecRow (rnd 1 i % 2 ^ 47 / 8 * 8 + 8) (rnd 2 i) (rnd 3 i)

def blockSizes : List Nat :=
  ((List.range (binHuge + 1)).map fun b => size b * intptrSize).eraseDups ++
    [24, 40, 3 * 4096, 5 * 4096 + 8, 7 * 65536]

/-- `blockoff <diff> <block size> <offset>`. -/
def blockoff : List String :=
  blockSizes.flatMap fun bs =>
    [0, 1, bs - 1, bs, bs + 1, 2 * bs - 1, 7 * bs + bs / 2, rnd 4 bs % (64 * bs)].map fun d =>
      s!"blockoff {d} {bs} {blockOffset d bs}"

/-- `adjust <address> <offset> <alignment> <adjust>`. -/
def adjust : List String :=
  (List.range 21).flatMap fun k =>
    let a := 2 ^ k
    [16, 0x7fff_0000_0010, rnd 5 k % 2 ^ 47 / 16 * 16, m64 - 16].flatMap fun p =>
      [0, 8, 100, rnd 6 k % a].map fun o => s!"adjust {p} {o} {a} {alignAdjust p o a}"

/-- `prefix <offset into first slice> <page bytes> <registered slices>`. -/
def prefixRows : List String :=
  let lens := [1, 65536, 65537, largePageSize - arenaSliceSize, largePageSize - arenaSliceSize + 1,
    largePageSize, largePageSize + 1, 2 * largePageSize, 2 ^ 30, 2 ^ 40 + 12345]
  [0, 4096, 65535].flatMap fun o => lens.map fun l =>
    s!"prefix {o} {l} {registeredEnd o l / arenaSliceSize}"

/-- `blockstart <block size> <os aligned> <guarded> <os page> <header> <offset>`. -/
def blockstart : List String :=
  let row (bs : Nat) (osAlign g : Bool) (os info : Nat) :=
    s!"blockstart {bs} {if osAlign then 1 else 0} {if g then 1 else 0} {os} {info} " ++
      s!"{pageBlockStartOffset bs osAlign g os info}"
  ((blockSizes ++ [16384 * 5, 65536 * 2]).flatMap fun bs => [false, true].flatMap fun g =>
    [4096, 16384, 65536].flatMap fun os => [304, 4000].map fun info => row bs false g os info) ++
    [row 4096 true false 4096 304, row 4096 true true 16384 304]

def all : List String :=
  ["# Written by `lake exe tables` from formal/Rimalloc/Spec/Arith.lean; do not edit."] ++
    bins ++ codec ++ blockoff ++ adjust ++ prefixRows ++ blockstart

end Rimalloc.Spec.Tables
