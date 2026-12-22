/-!
# The allocator's arithmetic

Functions that mirror rimalloc's size, alignment and address arithmetic on
64-bit targets, and what they guarantee. `lake exe tables` writes the
values the Rust code is compared with (`formal/tables/`, checked by
`core/src/allocator/spec_tables_tests.rs`), so each Rust function is checked
against the function proved here.

* Size classes (`core/src/allocator/page/bins.rs`): `bin_fits` (a request's bin
  holds it), `bin_tight` (the bin before it does not), `bin_in_table` (a
  large-enough request never reaches the huge or full bin), `wordSizes_mono`.
* Over-aligned allocation (`core/src/allocator/alloc/aligned.rs`): `adjust_lt`,
  `adjust_aligned`, `adjust_fits`.
* Finding a block from a pointer into it (`PagePtr::block_start_for`,
  `core/src/allocator/free.rs`): `blockStartFor_block`.
* The page map's registered prefix of a huge page
  (`core/src/allocator/page_map.rs`): `huge_prefix_covers`, the obligation
  `README.md` names.
* Free-list encoding (`core/src/allocator/block.rs`): `decode_encode`, so
  encoding is injective and a block is never mistaken for the null marker.
-/

namespace Rimalloc.Spec.Arith

/-! ## Constants (64-bit) -/

def intptrSize : Nat := 8
def arenaSliceSize : Nat := 8192 * intptrSize
def largePageSize : Nat := intptrSize * (8 * arenaSliceSize)
def largeMaxObjWords : Nat := largePageSize / 8 / intptrSize
def binHuge : Nat := 73
def pageMaxOverallocAlign : Nat := arenaSliceSize

/-! ## Size classes -/

/-- `PAGE_QUEUE_WORD_SIZES`: each bin's block size, in words. -/
def wordSizes : List Nat :=
  [1, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112,
   128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024, 1280, 1536, 1792, 2048,
   2560, 3072, 3584, 4096, 5120, 6144, 7168, 8192, 10240, 12288, 14336, 16384, 20480, 24576,
   28672, 32768, 40960, 49152, 57344, 65536, 81920, 98304, 114688, 131072, 163840, 196608,
   229376, 262144, 327680, 393216, 458752, 524288, largeMaxObjWords + 1]

def size (bin : Nat) : Nat := wordSizes.getD bin 0

/-- `bin_index_for_wsize`, as written. -/
def binOfWords (w : Nat) : Nat :=
  if w ≤ 8 then (if w ≤ 1 then 1 else (w + 1) &&& (2 ^ 64 - 2))
  else if w > largeMaxObjWords then binHuge
  else
    let n := w - 1
    let b := n.log2
    ((b <<< 2) + ((n >>> (b - 2)) &&& 3)) - 3

theorem wordSizes_length : wordSizes.length = binHuge + 1 := by decide

theorem wordSizes_mono : ∀ i, i + 1 < binHuge → size i ≤ size (i + 1) := by
  intro i hi
  have : (List.range (binHuge - 1)).all (fun i => size i ≤ size (i + 1)) = true := by decide
  simpa using List.all_eq_true.1 this i (by simp [binHuge] at hi ⊢; omega)

/-- Above eight words, the bin at `4 b + r - 3` holds `2^b + (r + 1) 2^(b-2)`
words, and the one before it `(4 + r) 2^(b-2)`. -/
theorem wordSizes_form {b r : Nat} (hb : 3 ≤ b) (hb' : b ≤ 15) (hr : r < 4) :
    size (4 * b + r - 3) = 2 ^ b + (r + 1) * 2 ^ (b - 2) ∧
    size (4 * b + r - 4) = (4 + r) * 2 ^ (b - 2) := by
  have : (List.range 16).all (fun b => !(3 ≤ b) ||
      (List.range 4).all (fun r =>
        size (4 * b + r - 3) == 2 ^ b + (r + 1) * 2 ^ (b - 2) &&
        size (4 * b + r - 4) == (4 + r) * 2 ^ (b - 2))) = true := by decide
  have hb2 := List.all_eq_true.1 this b (by simp; omega)
  simp only [hb, decide_true, Bool.not_true, Bool.false_or, List.all_eq_true, List.mem_range,
    Bool.and_eq_true, beq_iff_eq] at hb2
  exact hb2 r hr

/-- What the bit trick computes, above eight words: with `n = w - 1` and
`b = log2 n`, the bin is `4 b + r - 3` where `r` is the two bits of `n`
after its top bit. -/
theorem binOfWords_large {w : Nat} (h9 : 9 ≤ w) (hw : w ≤ largeMaxObjWords) :
    ∃ b r, 3 ≤ b ∧ b ≤ 15 ∧ r < 4 ∧ binOfWords w = 4 * b + r - 3 ∧
      (4 + r) * 2 ^ (b - 2) ≤ w - 1 ∧ w - 1 < (4 + r + 1) * 2 ^ (b - 2) := by
  have hL : largeMaxObjWords = 65536 := by decide
  rw [hL] at hw
  have hn0 : w - 1 ≠ 0 := by omega
  have hlo := Nat.log2_self_le hn0
  have hhi := Nat.lt_log2_self (n := w - 1)
  have hb3 : 3 ≤ (w - 1).log2 := by
    rcases Nat.lt_or_ge (w - 1).log2 3 with h | h
    · have : 2 ^ ((w - 1).log2 + 1) ≤ 2 ^ 3 := Nat.pow_le_pow_right (by omega) (by omega)
      omega
    · exact h
  have hb15 : (w - 1).log2 ≤ 15 := by
    have := (Nat.log2_lt hn0).2 (show w - 1 < 2 ^ 16 by omega)
    omega
  refine ⟨(w - 1).log2, (w - 1) / 2 ^ ((w - 1).log2 - 2) % 4, hb3, hb15, Nat.mod_lt _ (by omega),
    ?_, ?_⟩
  · simp only [binOfWords, show ¬ w ≤ 8 by omega, ↓reduceIte, show ¬ w > largeMaxObjWords by
      rw [hL]; omega, Nat.shiftLeft_eq, Nat.shiftRight_eq_div_pow]
    rw [show (3 : Nat) = 2 ^ 2 - 1 from rfl, Nat.and_two_pow_sub_one_eq_mod]
    omega
  · -- `q = n / 2^(b-2)` lies in `[4, 8)`.
    obtain ⟨P, hPd⟩ : ∃ P, P = 2 ^ ((w - 1).log2 - 2) := ⟨_, rfl⟩
    rw [← hPd]
    have hP : 2 ^ (w - 1).log2 = 4 * P := by
      rw [hPd, show (w - 1).log2 = (w - 1).log2 - 2 + 2 by omega, Nat.pow_add]
      simp only [Nat.add_sub_cancel]; omega
    have hP' : 2 ^ ((w - 1).log2 + 1) = 8 * P := by rw [Nat.pow_succ, hP]; omega
    have hPpos : 0 < P := by rw [hPd]; exact Nat.two_pow_pos _
    have hq4 : 4 ≤ (w - 1) / P := (Nat.le_div_iff_mul_le hPpos).2 (by omega)
    have hq8 : (w - 1) / P < 8 := (Nat.div_lt_iff_lt_mul hPpos).2 (by omega)
    have hr : (w - 1) / P % 4 = (w - 1) / P - 4 := by omega
    rw [hr, show 4 + ((w - 1) / P - 4) = (w - 1) / P by omega]
    have h1 := Nat.div_mul_le_self (w - 1) P
    have h2 := Nat.lt_mul_div_succ (w - 1) hPpos
    rw [Nat.mul_comm] at h2
    exact ⟨h1, h2⟩

/-- A request of `w` words fits the block size of its bin. -/
theorem bin_fits {w : Nat} (hw1 : 1 ≤ w) (hw : w ≤ largeMaxObjWords) : w ≤ size (binOfWords w) := by
  rcases Nat.lt_or_ge w 9 with h | h9
  · have : (List.range 9).all (fun w => w == 0 || decide (w ≤ size (binOfWords w))) = true := by
      decide
    have := List.all_eq_true.1 this w (by simp; omega)
    simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq] at this
    omega
  · obtain ⟨b, r, hb, hb', hr, hbin, _, hhi⟩ := binOfWords_large h9 hw
    rw [hbin, (wordSizes_form hb hb' hr).1]
    have : 2 ^ b = 4 * 2 ^ (b - 2) := by
      rw [show b = b - 2 + 2 by omega, Nat.pow_add]; simp; omega
    rw [this]
    have : (4 + r + 1) * 2 ^ (b - 2) = 4 * 2 ^ (b - 2) + (r + 1) * 2 ^ (b - 2) := by
      rw [Nat.add_mul, Nat.add_mul, Nat.add_mul]; omega
    omega

/-- A request above eight words does not fit the bin before its own: its bin
is the smallest that holds it. -/
theorem bin_tight {w : Nat} (h9 : 9 ≤ w) (hw : w ≤ largeMaxObjWords) :
    size (binOfWords w - 1) < w := by
  obtain ⟨b, r, hb, hb', hr, hbin, hlo, _⟩ := binOfWords_large h9 hw
  rw [hbin, show 4 * b + r - 3 - 1 = 4 * b + r - 4 by omega, (wordSizes_form hb hb' hr).2]
  omega

/-- A request of at most `LARGE_MAX_OBJ_WORDS` words maps to a normal bin
(never the huge or full bin), and a larger one to the huge bin. -/
theorem bin_in_table {w : Nat} (hw1 : 1 ≤ w) :
    (w ≤ largeMaxObjWords → 1 ≤ binOfWords w ∧ binOfWords w < binHuge) ∧
    (largeMaxObjWords < w → binOfWords w = binHuge) := by
  refine ⟨fun hw => ?_, fun hw => ?_⟩
  · rcases Nat.lt_or_ge w 9 with h | h9
    · have : (List.range 9).all (fun w => w == 0 ||
          (decide (1 ≤ binOfWords w) && decide (binOfWords w < binHuge))) = true := by decide
      have := List.all_eq_true.1 this w (by simp; omega)
      simp only [Bool.or_eq_true, beq_iff_eq, Bool.and_eq_true, decide_eq_true_eq] at this
      omega
    · obtain ⟨b, r, hb, hb', hr, hbin, _, _⟩ := binOfWords_large h9 hw
      rw [hbin]; simp [binHuge]; omega
  · have : largeMaxObjWords = 65536 := by decide
    simp only [binOfWords, show ¬ w ≤ 8 by omega, ↓reduceIte, hw]

/-- `bin_index_for_size`: a request of `n` bytes (`words_for_bytes` rounds up). -/
def wordsForBytes (n : Nat) : Nat := (n + intptrSize - 1) / intptrSize
def binOfBytes (n : Nat) : Nat := binOfWords (wordsForBytes n)

/-- A request of `n` bytes fits its bin's block size (`bin_block_size`, in bytes). -/
theorem bytes_fit {n : Nat} (hn : n ≤ largeMaxObjWords * intptrSize) :
    n ≤ size (binOfBytes n) * intptrSize := by
  have hL : largeMaxObjWords = 65536 := by decide
  rw [hL] at hn
  simp only [binOfBytes, wordsForBytes, intptrSize] at *
  rcases Nat.eq_zero_or_pos n with rfl | hpos
  · exact Nat.zero_le _
  · have h := bin_fits (w := (n + 8 - 1) / 8) (by omega) (by rw [hL]; omega)
    omega

/-! ## Over-aligned allocation (`alloc_aligned_by_overallocating`) -/

/-- How far the block at `p` moves so that `p + adjust + offset` is a
multiple of `a` (`a` a power of two; Rust's address sum wraps). -/
def alignAdjust (p offset a : Nat) : Nat :=
  let poffset := ((p + offset) % 2 ^ 64) &&& (a - 1)
  if poffset = 0 then 0 else a - poffset

theorem poffset_eq {p offset k : Nat} (hk : k ≤ 64) :
    ((p + offset) % 2 ^ 64) &&& (2 ^ k - 1) = (p + offset) % 2 ^ k := by
  rw [Nat.and_two_pow_sub_one_eq_mod, Nat.mod_mod_of_dvd _ (Nat.pow_dvd_pow 2 hk)]

theorem adjust_lt {p offset k : Nat} (hk : k ≤ 64) : alignAdjust p offset (2 ^ k) < 2 ^ k := by
  have := Nat.two_pow_pos k
  simp only [alignAdjust, poffset_eq hk]
  split <;> omega

theorem adjust_aligned {p offset k : Nat} (hk : k ≤ 64) :
    (p + offset + alignAdjust p offset (2 ^ k)) % 2 ^ k = 0 := by
  have := Nat.two_pow_pos k
  have hm := Nat.mod_lt (p + offset) this
  simp only [alignAdjust, poffset_eq hk]
  split
  · rename_i h; simpa using h
  · rename_i h
    rw [Nat.add_mod, Nat.mod_eq_of_lt (show 2 ^ k - (p + offset) % 2 ^ k < 2 ^ k by omega),
      show (p + offset) % 2 ^ k + (2 ^ k - (p + offset) % 2 ^ k) = 2 ^ k by omega, Nat.mod_self]

/-- The over-allocated block (`max size 16 + a - 1` bytes) still holds the
request after the move. -/
theorem adjust_fits {p offset k size : Nat} (hk : k ≤ 64) :
    alignAdjust p offset (2 ^ k) + size ≤ max size 16 + 2 ^ k - 1 := by
  have := adjust_lt (p := p) (offset := offset) hk
  omega

/-! ## A block from a pointer into it (`PagePtr::block_start_for`) -/

def isPow2 (n : Nat) : Bool := n != 0 && (n &&& (n - 1)) == 0

/-- `block_offset`: how far `diff` bytes past the page's first block lies
from the start of its block. -/
def blockOffset (diff bs : Nat) : Nat := if isPow2 bs then diff &&& (bs - 1) else diff % bs

theorem isPow2_two_pow (k : Nat) (hk : k < 64) : isPow2 (2 ^ k) = true := by
  have : (List.range 64).all (fun k => isPow2 (2 ^ k)) = true := by decide
  exact List.all_eq_true.1 this k (by simp; omega)

/-- Rust's `is_power_of_two` test (`n & (n - 1) == 0`) means `n = 2 ^ k`: if
`n = 2 ^ b + r` with `0 < r < 2 ^ b`, then `n` and `n - 1` share bit `b`. -/
theorem isPow2_iff {n : Nat} (hn : n < 2 ^ 64) : isPow2 n = true ↔ ∃ k, k < 64 ∧ n = 2 ^ k := by
  refine ⟨fun h => ?_, fun ⟨k, hk, e⟩ => e ▸ isPow2_two_pow k hk⟩
  simp only [isPow2, Bool.and_eq_true, bne_iff_ne, ne_eq, beq_iff_eq] at h
  obtain ⟨h0, hand⟩ := h
  refine ⟨n.log2, (Nat.log2_lt h0).2 hn, ?_⟩
  have hlo := Nat.log2_self_le h0
  have hhi := Nat.lt_log2_self (n := n)
  rw [Nat.pow_succ] at hhi
  refine Nat.le_antisymm (Nat.le_of_not_gt fun hgt => ?_) hlo
  have hsplit : n - 1 = 2 ^ n.log2 + (n - 1 - 2 ^ n.log2) := by omega
  have hr : n - 1 - 2 ^ n.log2 < 2 ^ n.log2 := by omega
  have hb := congrArg (fun x => x.testBit n.log2) hand
  simp only [Nat.testBit_and, Nat.zero_testBit, Nat.testBit_log2 h0, Bool.true_and] at hb
  rw [hsplit, Nat.testBit_two_pow_add_eq, Nat.testBit_lt_two_pow hr] at hb
  simp at hb

/-- For a block size `bs > 0` and `diff` bytes into a page's blocks, the
offset from the start of the block holding that byte. -/
theorem blockOffset_eq {diff bs : Nat} (hbs : 0 < bs) (hlt : bs < 2 ^ 64) :
    blockOffset diff bs = diff % bs := by
  simp only [blockOffset]
  split
  · rename_i h
    obtain ⟨k, -, rfl⟩ := (isPow2_iff hlt).1 h
    exact Nat.and_two_pow_sub_one_eq_mod diff k
  · rfl

/-- `block_start_for` lands on the start of the block that holds the byte:
`start + i bs + j` (with `j < bs`) maps to `start + i bs`. -/
theorem blockStart_of_interior {i j bs : Nat} (hj : j < bs) (hlt : bs < 2 ^ 64) :
    i * bs + j - blockOffset (i * bs + j) bs = i * bs := by
  rw [blockOffset_eq (by omega) hlt, Nat.mul_comm, Nat.mul_add_mod, Nat.mod_eq_of_lt hj]
  omega

/-! ## Free-list encoding (`EncodedWord::encode_block` / `decode_raw`) -/

/-- `((x ^ k1).rotate_left(k0 as u32)).wrapping_add(k0)`. -/
def encode (x k0 k1 : BitVec 64) : BitVec 64 := (x ^^^ k1).rotateLeft (k0.toNat % 2 ^ 32) + k0
/-- `(e.wrapping_sub(k0)).rotate_right(k0 as u32) ^ k1`. -/
def decode (e k0 k1 : BitVec 64) : BitVec 64 := (e - k0).rotateRight (k0.toNat % 2 ^ 32) ^^^ k1

theorem rotateRight_rotateLeft (y : BitVec 64) (r : Nat) : (y.rotateLeft r).rotateRight r = y := by
  apply BitVec.eq_of_getElem_eq; intro i hi
  rw [BitVec.getElem_rotateRight]
  split
  · rw [BitVec.getElem_rotateLeft]; split
    · congr 1; omega
    · congr 1; omega
  · rw [BitVec.getElem_rotateLeft]; split
    · congr 1; omega
    · congr 1; omega

/-- Decoding inverts encoding for every pair of keys, so encoding is
injective. -/
theorem decode_encode (x k0 k1 : BitVec 64) : decode (encode x k0 k1) k0 k1 = x := by
  simp [encode, decode, BitVec.add_sub_cancel, rotateRight_rotateLeft, BitVec.xor_assoc]

/-- `decode_raw` returns null exactly for the page's null marker, so a list
never ends early at a block and never continues past its end, given that no
block lives at the page metadata's address. -/
theorem decode_null_iff (x nullCtx k0 k1 : BitVec 64) :
    decode (encode x k0 k1) k0 k1 = nullCtx ↔ x = nullCtx := by
  rw [decode_encode]

/-! ## The page map's prefix of a huge page (`page_map::slice_range`) -/

/-- The bytes of a page the map registers: all of it, except that a page
bigger than a large page registers `LARGE_PAGE_SIZE - ARENA_SLICE_SIZE`. -/
def registeredLen (areaLen : Nat) : Nat :=
  if areaLen > largePageSize then largePageSize - arenaSliceSize else areaLen

/-- The registered slices, from the slice holding the page's start (at
`startOff` into it), end here, relative to that slice. -/
def registeredEnd (startOff areaLen : Nat) : Nat :=
  (startOff + registeredLen areaLen + arenaSliceSize - 1) / arenaSliceSize * arenaSliceSize

/-- A byte `off` into a page is covered by the map when it lies in the page
and below `LARGE_PAGE_SIZE - ARENA_SLICE_SIZE`. -/
theorem prefix_covers {startOff areaLen off : Nat} (hin : off < areaLen)
    (hsmall : off < largePageSize - arenaSliceSize) : startOff + off < registeredEnd startOff areaLen := by
  have hS : arenaSliceSize = 65536 := by decide
  have hL : largePageSize = 4194304 := by decide
  simp only [registeredEnd, registeredLen, hS, hL] at *
  have key : ∀ m, m < (m + 65536 - 1) / 65536 * 65536 + 1 := fun m => by omega
  split <;> omega

/-- `page_block_start_offset`: where a page's first block starts. -/
def alignUp (x a : Nat) : Nat := (x + a - 1) / a * a
def pageAlign : Nat := arenaSliceSize
def pageBlockStartOffset (bs : Nat) (osAlign guarded : Bool) (osPage info : Nat) : Nat :=
  if osAlign then pageAlign
  else if bs % osPage = 0 ∧ (osPage ≤ pageAlign / 4 ∨ (guarded ∧ osPage ≤ pageAlign ∧ bs > osPage))
    then alignUp info osPage
  else if isPow2 bs ∧ bs ≤ 4096 then alignUp info bs
  else if bs % 4096 = 0 then alignUp info 4096
  else info

theorem alignUp_le {x a m : Nat} (ha : 0 < a) (hd : a ∣ m) (hx : x ≤ m) : alignUp x a ≤ m := by
  obtain ⟨c, rfl⟩ := hd
  simp only [alignUp]
  have hc := Nat.mul_comm a c
  have : (x + a - 1) / a ≤ c := (Nat.div_le_iff_le_mul_add_pred ha).2 (by omega)
  calc (x + a - 1) / a * a ≤ c * a := Nat.mul_le_mul_right _ this
    _ = a * c := Nat.mul_comm _ _

/-- The first block starts at most `PAGE_ALIGN` (64 KiB) into its page, when
the OS page size divides `PAGE_ALIGN` and the page header fits in it. -/
theorem blockStart_le {bs info osPage : Nat} {osAlign guarded : Bool}
    (hos : 0 < osPage) (hosd : osPage ∣ pageAlign) (hinfo : info ≤ pageAlign) :
    pageBlockStartOffset bs osAlign guarded osPage info ≤ pageAlign := by
  have hP : pageAlign = 65536 := by decide
  simp only [pageBlockStartOffset]
  split
  · exact Nat.le_refl _
  split
  · exact alignUp_le hos hosd hinfo
  split
  · rename_i h
    obtain ⟨k, hk, rfl⟩ := (isPow2_iff (by omega)).1 h.1
    have : k ≤ 12 := by
      rcases Nat.lt_or_ge k 13 with h' | h'
      · omega
      · have h13 : (8192 : Nat) ≤ 2 ^ k := by
          have := Nat.pow_le_pow_right (show 0 < 2 by omega) h'; simpa using this
        omega
    exact alignUp_le (Nat.two_pow_pos k) (by rw [hP]; exact ⟨2 ^ (16 - k), by
      rw [← Nat.pow_add, show k + (16 - k) = 16 by omega]⟩) hinfo
  split
  · exact alignUp_le (by omega) (by rw [hP]; exact ⟨16, rfl⟩) hinfo
  · exact hinfo

/-- The page map's prefix rule: every pointer an allocation returns is
registered. It lies `blockStart + adjust` into its page, where the first
block starts at most 64 KiB in (`blockStart_le`, or exactly 64 KiB for an
OS-aligned huge page) and the over-alignment moves it less than
`PAGE_MAX_OVERALLOC_ALIGN` = 64 KiB (`adjust_lt`; larger alignments use an
OS-aligned page and move it 0), so it is less than 128 KiB in. -/
theorem huge_prefix_covers {startOff areaLen blockStart adjust : Nat}
    (hin : blockStart + adjust < areaLen) (hbs : blockStart ≤ pageAlign)
    (hadj : adjust < pageMaxOverallocAlign) :
    startOff + (blockStart + adjust) < registeredEnd startOff areaLen := by
  have : pageAlign = 65536 := by decide
  have : pageMaxOverallocAlign = 65536 := by decide
  have : largePageSize - arenaSliceSize = 4128768 := by decide
  exact prefix_covers hin (by omega)

end Rimalloc.Spec.Arith
