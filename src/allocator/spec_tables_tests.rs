//! Checks rimalloc's size, alignment and address arithmetic against the
//! functions `formal/Rimalloc/Spec/Arith.lean` proves correct, on the values in
//! `spec_tables.txt` (written by `lake exe tables`; `scripts/check-formal.sh`
//! fails when it is stale). The bins are compared for every word count.

use core::ptr;

use super::alloc::aligned::align_adjust;
use super::arena::page_block_start_offset_with;
use super::block::{BlockPtr, EncodedWord, PageKeys};
use super::config::{BIN_HUGE, LARGE_MAX_OBJ_WORDS};
use super::free::block_offset;
use super::page::PagePtr;
use super::page::bins::{bin_block_size, bin_index_for_wsize};
use super::page_map::registered_slices;

const TABLES: &str = include_str!("spec_tables.txt");

/// The rows of one kind, as numbers; panics if there are none.
fn rows(kind: &'static str) -> Vec<Vec<usize>> {
    let rows: Vec<Vec<usize>> = TABLES
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            (fields.next() == Some(kind)).then(|| {
                fields
                    .map(|v| v.parse().expect("spec table value"))
                    .collect()
            })
        })
        .collect();
    assert!(!rows.is_empty(), "no `{kind}` rows in spec_tables.txt");
    rows
}

#[test]
fn bins_and_block_sizes_match_the_spec_for_every_word_count() {
    let runs = rows("bin");
    for (i, run) in runs.iter().enumerate() {
        let end = runs
            .get(i + 1)
            .map_or(LARGE_MAX_OBJ_WORDS + 2, |next| next[0]);
        for words in run[0]..end {
            assert_eq!(bin_index_for_wsize(words), run[1], "{words} words");
        }
    }
    let sizes = rows("size");
    assert_eq!(sizes.len(), BIN_HUGE + 1);
    for row in sizes {
        assert_eq!(bin_block_size(row[0]), row[1], "bin {}", row[0]);
    }
}

#[test]
fn free_list_encoding_matches_the_spec() {
    for row in rows("codec") {
        let [x, k0, k1, encoded] = row[..] else {
            panic!("bad codec row {row:?}")
        };
        let keys = PageKeys::from_raw([k0, k1]);
        // SAFETY: both addresses are nonzero; neither pointer is dereferenced,
        // since encoding reads only addresses.
        let (block, page) = unsafe {
            (
                BlockPtr::new_unchecked(ptr::without_provenance_mut(x)),
                PagePtr::new_unchecked(ptr::without_provenance_mut(x ^ 0x40)),
            )
        };
        assert_eq!(
            EncodedWord::encode_block(Some(block), page, keys).get(),
            encoded,
            "{row:?}"
        );
        assert_eq!(
            EncodedWord::new(encoded)
                .decode_block(block.as_ptr(), page, keys)
                .map(BlockPtr::as_ptr),
            Some(block.as_ptr()),
            "{row:?}"
        );
    }
}

#[test]
fn block_offset_matches_the_spec() {
    for row in rows("blockoff") {
        let [diff, block_size, offset] = row[..] else {
            panic!("bad blockoff row {row:?}")
        };
        assert_eq!(block_offset(diff, block_size), offset, "{row:?}");
    }
}

#[test]
fn align_adjust_matches_the_spec() {
    for row in rows("adjust") {
        let [addr, offset, alignment, adjust] = row[..] else {
            panic!("bad adjust row {row:?}")
        };
        assert_eq!(align_adjust(addr, offset, alignment), adjust, "{row:?}");
    }
}

#[test]
fn page_map_prefix_matches_the_spec() {
    for row in rows("prefix") {
        let [first_slice_offset, byte_len, slices] = row[..] else {
            panic!("bad prefix row {row:?}")
        };
        assert_eq!(
            registered_slices(first_slice_offset, byte_len),
            Some(slices),
            "{row:?}"
        );
    }
}

#[test]
fn page_block_start_offset_matches_the_spec() {
    let guarded = usize::from(cfg!(feature = "guarded"));
    let mut checked = 0;
    for row in rows("blockstart") {
        let [block_size, os_align, row_guarded, os_page, info, offset] = row[..] else {
            panic!("bad blockstart row {row:?}")
        };
        if row_guarded != guarded {
            continue;
        }
        assert_eq!(
            page_block_start_offset_with(block_size, os_align != 0, os_page, info),
            offset,
            "{row:?}"
        );
        checked += 1;
    }
    assert!(checked > 0);
}
