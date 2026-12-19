use super::*;

#[test]
fn requested_size_padding_checks_overflow() {
    assert!(RequestedSize::new(16).checked_padded().is_ok());
    let largest = RequestedSize::new(usize::MAX).checked_padded();
    if crate::allocator::config::PADDING_SIZE == 0 {
        assert_eq!(largest.unwrap().get(), usize::MAX);
    } else {
        assert_eq!(largest, Err(AllocSizeError::Overflow));
    }
}

#[test]
fn usable_size_checked_sub_reports_underflow() {
    assert_eq!(UsableSize::new(16).checked_sub(4), Ok(UsableSize::new(12)));
    assert_eq!(
        UsableSize::new(3).checked_sub(4),
        Err(AllocSizeError::Overflow)
    );
}

#[test]
fn scalar_constructors_preserve_zero_and_upper_bound_values() {
    assert_eq!(RequestedSize::new(0).get(), 0);
    assert_eq!(RequestedSize::new(usize::MAX).get(), usize::MAX);
    assert_eq!(UsableSize::new(0).get(), 0);
    assert_eq!(UsableSize::new(usize::MAX).get(), usize::MAX);
    assert_eq!(UsedBlockCount::new(u16::MAX).get(), u16::MAX);
    assert_eq!(ReservedBlockCount::new(u16::MAX).get(), u16::MAX);
}

#[test]
fn scalar_constructor_boundaries_cover_overflow_and_limits() {
    let max_power_of_two = 1usize << (usize::BITS - 1);
    assert_eq!(
        Alignment::new(max_power_of_two).map(Alignment::get),
        Some(max_power_of_two)
    );

    let max_capacity = PageCapacity::new(
        UsedBlockCount::new(u16::MAX),
        u16::MAX,
        ReservedBlockCount::new(u16::MAX),
    )
    .expect("u16 max is valid when used and reserved match");
    assert_eq!(max_capacity.get(), u16::MAX);
    assert!(
        max_capacity
            .add(
                UsedBlockCount::new(u16::MAX),
                1,
                ReservedBlockCount::new(u16::MAX)
            )
            .is_none()
    );

    assert_eq!(
        SliceCount::from_usize(u32::MAX as usize).map(SliceCount::get),
        Some(u32::MAX)
    );
    assert!(SliceCount::from_usize(u32::MAX as usize + 1).is_none());
}

#[test]
fn block_size_usable_subtracts_padding_domain() {
    let raw = crate::allocator::config::PADDING_SIZE + 64;
    let block = unsafe { BlockSize::new_unchecked(raw) };
    assert_eq!(block.usable().get(), 64);
}

#[test]
fn wsize_rounds_byte_size_up_to_words() {
    use crate::internal::words_for_bytes;
    let word = core::mem::size_of::<usize>();
    assert_eq!(words_for_bytes(0), 0);
    assert_eq!(words_for_bytes(1), 1);
    assert_eq!(words_for_bytes(word), 1);
    assert_eq!(words_for_bytes(word + 1), 2);
}

#[test]
fn page_count_domains_preserve_raw_counts() {
    let used = UsedBlockCount::new(3);
    let reserved = ReservedBlockCount::new(9);

    assert_eq!(used.get(), 3);
    assert_eq!(used.increment_wrapping().get(), 4);
    assert_eq!(used.decrement().get(), 2);

    assert_eq!(reserved.get(), 9);
    assert_eq!(reserved.as_usize(), 9);
}

#[test]
fn page_capacity_checks_used_capacity_reserved_ordering() {
    let used = UsedBlockCount::new(3);
    let reserved = ReservedBlockCount::new(9);

    let capacity = PageCapacity::new(used, 6, reserved).expect("valid page capacity");
    assert_eq!(capacity.get(), 6);
    assert_eq!(capacity.as_usize(), 6);
    assert_eq!(
        capacity.add(used, 2, reserved).map(PageCapacity::get),
        Some(8)
    );

    assert!(PageCapacity::new(UsedBlockCount::new(7), 6, reserved).is_none());
    assert!(PageCapacity::new(used, 10, reserved).is_none());
    assert!(capacity.add(used, 4, reserved).is_none());
}

#[test]
fn numa_node_models_any_and_normalized_affinity() {
    let any = NumaNode::Any;
    let node = NumaNode::Node(5);

    assert!(any.is_any());
    assert!(!node.is_any());
    assert!(NumaNode::Node(2).is_suitable_for(any));
    assert!(any.is_suitable_for(node));
    assert!(NumaNode::Node(5).is_suitable_for(node));
    assert!(!NumaNode::Node(4).is_suitable_for(node));
}

#[test]
fn os_page_size_preserves_nonzero_raw_value() {
    let page_size = unsafe { OsPageSize::new_unchecked(4096) };
    assert_eq!(page_size.get(), 4096);
}

#[test]
fn diagnostic_variants_are_distinct() {
    assert_ne!(DiagnosticError::Corruption, DiagnosticError::InvalidInput);
    assert_ne!(DiagnosticError::Overflow, DiagnosticError::OutOfMemory);
    assert_ne!(DiagnosticError::OutOfMemory, DiagnosticError::Recoverable);
}

#[test]
fn bin_rejects_indexes_outside_page_queue_table() {
    assert_eq!(Bin::new(0).map(|bin| bin.0), Some(0));
    assert_eq!(
        Bin::new((crate::allocator::config::BIN_COUNT - 1) as u16).map(|bin| bin.0),
        Some((crate::allocator::config::BIN_COUNT - 1) as u16)
    );
    assert!(Bin::new(crate::allocator::config::BIN_COUNT as u16).is_none());

    let unchecked = unsafe { Bin::new_unchecked(3) };
    assert_eq!(unchecked.0, 3);
}

#[test]
fn arena_index_rejects_indexes_outside_arena_table() {
    assert_eq!(ArenaIndex::new(0).map(ArenaIndex::get), Some(0));
    assert_eq!(
        ArenaIndex::new((crate::allocator::config::MAX_ARENAS - 1) as u16).map(ArenaIndex::get),
        Some((crate::allocator::config::MAX_ARENAS - 1) as u16)
    );
    assert!(ArenaIndex::new(crate::allocator::config::MAX_ARENAS as u16).is_none());
    assert_eq!(ArenaIndex::from_usize(1).map(ArenaIndex::get), Some(1));
    assert!(ArenaIndex::from_usize(crate::allocator::config::MAX_ARENAS).is_none());
    assert!(ArenaIndex::from_usize(u16::MAX as usize + 1).is_none());

    let unchecked = unsafe { ArenaIndex::new_unchecked(3) };
    assert_eq!(unchecked.get(), 3);
}

#[test]
fn page_map_indexes_enforce_domain_bounds() {
    assert_eq!(PageMapIndex::new(0).map(PageMapIndex::get), Some(0));
    assert_eq!(
        PageMapIndex::new(crate::allocator::page_map::PAGE_MAP_MAX_COUNT - 1)
            .map(PageMapIndex::get),
        Some(crate::allocator::page_map::PAGE_MAP_MAX_COUNT - 1)
    );
    assert!(PageMapIndex::new(crate::allocator::page_map::PAGE_MAP_MAX_COUNT).is_none());
    assert!(PageMapIndex::new(usize::MAX).is_none());

    assert_eq!(PageMapSubIndex::new(0).map(PageMapSubIndex::get), Some(0));
    assert_eq!(
        PageMapSubIndex::new(crate::allocator::page_map::PAGE_MAP_SUB_COUNT - 1)
            .map(PageMapSubIndex::get),
        Some(crate::allocator::page_map::PAGE_MAP_SUB_COUNT - 1)
    );
    assert!(PageMapSubIndex::new(crate::allocator::page_map::PAGE_MAP_SUB_COUNT).is_none());
    assert!(PageMapSubIndex::new(usize::MAX).is_none());
}

#[test]
fn alignment_accepts_only_nonzero_power_of_two() {
    assert_eq!(Alignment::new(1).map(Alignment::get), Some(1));
    assert_eq!(Alignment::new(64).map(Alignment::get), Some(64));
    assert!(Alignment::new(0).is_none());
    assert!(Alignment::new(24).is_none());
}

#[test]
fn slice_count_rejects_zero_and_too_large_values() {
    const ZERO: Option<SliceCount> = SliceCount::from_usize(0);
    const SEVEN: Option<SliceCount> = SliceCount::from_usize(7);
    const OVERFLOW: Option<SliceCount> = SliceCount::from_usize(u32::MAX as usize + 1);
    assert!(ZERO.is_none());
    assert_eq!(SEVEN.map(SliceCount::get), Some(7));
    assert!(OVERFLOW.is_none());
    assert!(SliceCount::from_usize(usize::MAX).is_none());
}

#[test]
fn purge_delay_decodes_negative_zero_and_positive_options() {
    assert_eq!(PurgeDelay::from_raw(i64::MIN), PurgeDelay::Disabled);
    assert_eq!(PurgeDelay::from_raw(-1), PurgeDelay::Disabled);
    assert_eq!(PurgeDelay::from_raw(0), PurgeDelay::Immediate);
    assert_eq!(PurgeDelay::from_raw(1), PurgeDelay::DelayedMs(1));
    assert_eq!(
        PurgeDelay::from_raw(i64::MAX),
        PurgeDelay::DelayedMs(i64::MAX)
    );
}

#[test]
fn purge_expire_keeps_the_stored_word_and_its_sentinels() {
    assert_eq!(PurgeExpire::from_raw(0), PurgeExpire::Unscheduled);
    assert_eq!(PurgeExpire::from_raw(7), PurgeExpire::At(7));
    assert_eq!(PurgeExpire::from_raw(i64::MAX), PurgeExpire::Deferred);
    for raw in [i64::MIN, -5, 0, 1, 1000, i64::MAX - 1, i64::MAX] {
        assert_eq!(PurgeExpire::from_raw(raw).into_raw(), raw);
    }

    assert_eq!(PurgeExpire::schedule(Some(0), 0), PurgeExpire::At(1));
    assert_eq!(PurgeExpire::schedule(Some(100), 10), PurgeExpire::At(110));
    // A deadline that saturates, or one set without a clock, waits for a forced collection.
    assert_eq!(
        PurgeExpire::schedule(Some(i64::MAX - 1), 10),
        PurgeExpire::Deferred
    );
    assert_eq!(PurgeExpire::schedule(None, 10), PurgeExpire::Deferred);

    assert!(PurgeExpire::DUE_NOW.is_due_at(0));
    assert!(!PurgeExpire::DUE_NOW.is_pending_at(0));
    assert!(PurgeExpire::DUE_NOW.is_due_at(i64::MAX));
}

#[test]
fn purge_expire_is_pending_before_its_deadline_and_due_from_it() {
    let at = PurgeExpire::At(100);
    assert!(at.is_pending_at(99) && !at.is_due_at(99));
    assert!(!at.is_pending_at(100) && at.is_due_at(100));
    assert!(!at.is_pending_at(101) && at.is_due_at(101));

    for now in [0, 100, i64::MAX] {
        assert!(!PurgeExpire::Unscheduled.is_pending_at(now));
        assert!(!PurgeExpire::Unscheduled.is_due_at(now));
    }

    // Only a forced collection, which passes the largest timestamp, reaches a deferred purge.
    assert!(PurgeExpire::Deferred.is_pending_at(i64::MAX - 1));
    assert!(!PurgeExpire::Deferred.is_due_at(i64::MAX - 1));
    assert!(!PurgeExpire::Deferred.is_pending_at(i64::MAX));
    assert!(PurgeExpire::Deferred.is_due_at(i64::MAX));
}

#[test]
fn purge_expire_min_and_max_scheduled_order_deadlines() {
    assert_eq!(
        PurgeExpire::Unscheduled.min_scheduled(PurgeExpire::Unscheduled),
        PurgeExpire::Unscheduled
    );
    assert_eq!(
        PurgeExpire::Unscheduled.min_scheduled(PurgeExpire::At(50)),
        PurgeExpire::At(50)
    );
    assert_eq!(
        PurgeExpire::At(50).min_scheduled(PurgeExpire::Unscheduled),
        PurgeExpire::At(50)
    );
    assert_eq!(
        PurgeExpire::At(50).min_scheduled(PurgeExpire::At(20)),
        PurgeExpire::At(20)
    );
    assert_eq!(
        PurgeExpire::Deferred.min_scheduled(PurgeExpire::At(50)),
        PurgeExpire::At(50)
    );
    assert_eq!(
        PurgeExpire::At(50).min_scheduled(PurgeExpire::DUE_NOW),
        PurgeExpire::DUE_NOW
    );

    assert_eq!(
        PurgeExpire::Unscheduled.max_scheduled(PurgeExpire::At(50)),
        PurgeExpire::At(50)
    );
    assert_eq!(
        PurgeExpire::At(50).max_scheduled(PurgeExpire::At(200)),
        PurgeExpire::At(200)
    );
    assert_eq!(
        PurgeExpire::Deferred.max_scheduled(PurgeExpire::At(200)),
        PurgeExpire::Deferred
    );
    assert_eq!(
        PurgeExpire::DUE_NOW.max_scheduled(PurgeExpire::At(1)),
        PurgeExpire::At(1)
    );
}

#[test]
fn atomic_purge_expire_schedules_only_while_unscheduled() {
    let expire = AtomicPurgeExpire::unscheduled();
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Unscheduled);
    assert!(expire.try_schedule(PurgeExpire::At(50)));
    assert!(!expire.try_schedule(PurgeExpire::At(60)));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(50));

    expire.clear(Ordering::Relaxed);
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Unscheduled);
    assert!(expire.try_schedule(PurgeExpire::Deferred));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Deferred);

    expire.clear(Ordering::Relaxed);
    assert!(expire.try_schedule(PurgeExpire::At(60)));
    assert_eq!(expire.take(), PurgeExpire::At(60));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Unscheduled);
    assert_eq!(expire.take(), PurgeExpire::Unscheduled);
}

#[test]
fn atomic_purge_expire_arm_schedules_and_tightens_monotonically() {
    let expire = AtomicPurgeExpire::unscheduled();
    assert!(!expire.arm(PurgeExpire::Unscheduled));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Unscheduled);

    assert!(expire.arm(PurgeExpire::Deferred));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Deferred);
    assert!(!expire.arm(PurgeExpire::Deferred));

    // Tightens `Deferred -> At(100) -> At(50) -> DUE_NOW` and never loosens.
    assert!(expire.arm(PurgeExpire::At(100)));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(100));
    assert!(!expire.arm(PurgeExpire::At(200)));
    assert!(!expire.arm(PurgeExpire::At(100)));
    assert!(!expire.arm(PurgeExpire::Deferred));
    assert!(expire.arm(PurgeExpire::At(50)));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(50));
    assert!(expire.arm(PurgeExpire::DUE_NOW));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::DUE_NOW);
    assert!(!expire.arm(PurgeExpire::At(1)));
    assert!(!expire.arm(PurgeExpire::DUE_NOW));

    // Arms directly from `Unscheduled` to `At` or `DUE_NOW`.
    expire.clear(Ordering::Relaxed);
    assert!(expire.arm(PurgeExpire::At(42)));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(42));
    expire.clear(Ordering::Relaxed);
    assert!(expire.arm(PurgeExpire::DUE_NOW));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::DUE_NOW);
}

#[test]
fn atomic_purge_expire_try_tighten_never_resurrects_or_loosens() {
    let expire = AtomicPurgeExpire::unscheduled();
    assert!(!expire.try_tighten(PurgeExpire::At(10)));
    assert!(!expire.try_tighten(PurgeExpire::DUE_NOW));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::Unscheduled);

    assert!(expire.try_schedule(PurgeExpire::At(100)));
    assert!(!expire.try_tighten(PurgeExpire::At(200)));
    assert!(!expire.try_tighten(PurgeExpire::At(100)));
    assert!(!expire.try_tighten(PurgeExpire::Deferred));
    assert!(!expire.try_tighten(PurgeExpire::Unscheduled));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(100));

    assert!(expire.try_tighten(PurgeExpire::At(50)));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(50));
    assert!(expire.try_tighten(PurgeExpire::DUE_NOW));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::DUE_NOW);

    expire.clear(Ordering::Relaxed);
    assert!(expire.try_schedule(PurgeExpire::Deferred));
    assert!(expire.try_tighten(PurgeExpire::At(50)));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::At(50));

    expire.clear(Ordering::Relaxed);
    assert!(expire.try_schedule(PurgeExpire::Deferred));
    assert!(expire.try_tighten(PurgeExpire::DUE_NOW));
    assert_eq!(expire.load(Ordering::Relaxed), PurgeExpire::DUE_NOW);
}

#[test]
fn arena_eager_commit_decodes_option_values() {
    assert_eq!(ArenaEagerCommit::from_raw(0), ArenaEagerCommit::Never);
    assert_eq!(ArenaEagerCommit::from_raw(-1), ArenaEagerCommit::Never);
    assert_eq!(ArenaEagerCommit::from_raw(3), ArenaEagerCommit::Never);
    assert_eq!(ArenaEagerCommit::from_raw(1), ArenaEagerCommit::Always);
    assert_eq!(ArenaEagerCommit::from_raw(2), ArenaEagerCommit::Auto);

    assert!(!ArenaEagerCommit::Never.is_enabled(|| true));
    assert!(ArenaEagerCommit::Always.is_enabled(|| unreachable!()));
    assert!(ArenaEagerCommit::Auto.is_enabled(|| true));
    assert!(!ArenaEagerCommit::Auto.is_enabled(|| false));
}

#[test]
fn page_commit_on_demand_decodes_option_values() {
    assert_eq!(PageCommitOnDemand::from_raw(0), PageCommitOnDemand::Never);
    assert_eq!(PageCommitOnDemand::from_raw(1), PageCommitOnDemand::Always);
    assert_eq!(PageCommitOnDemand::from_raw(-1), PageCommitOnDemand::Always);
    assert_eq!(PageCommitOnDemand::from_raw(3), PageCommitOnDemand::Always);
    assert_eq!(
        PageCommitOnDemand::from_raw(2),
        PageCommitOnDemand::UnlessOvercommit
    );

    assert!(PageCommitOnDemand::Never.commits_up_front(false));
    assert!(!PageCommitOnDemand::Always.commits_up_front(true));
    assert!(PageCommitOnDemand::UnlessOvercommit.commits_up_front(true));
    assert!(!PageCommitOnDemand::UnlessOvercommit.commits_up_front(false));
}

#[test]
fn thp_policy_decodes_option_values() {
    assert_eq!(ThpPolicy::from_raw(0), ThpPolicy::Off);
    assert_eq!(ThpPolicy::from_raw(1), ThpPolicy::On);
    assert_eq!(ThpPolicy::from_raw(-1), ThpPolicy::On);
    assert_eq!(ThpPolicy::from_raw(3), ThpPolicy::On);
    assert_eq!(ThpPolicy::from_raw(2), ThpPolicy::OnWithThpSizedPurge);

    assert!(!ThpPolicy::Off.is_enabled());
    assert!(ThpPolicy::On.is_enabled());
    assert!(ThpPolicy::OnWithThpSizedPurge.is_enabled());
}

#[test]
fn destroy_on_exit_decodes_option_values() {
    assert_eq!(DestroyOnExit::from_raw(0), DestroyOnExit::No);
    assert_eq!(DestroyOnExit::from_raw(1), DestroyOnExit::Yes);
    assert_eq!(DestroyOnExit::from_raw(-1), DestroyOnExit::Yes);
    assert_eq!(
        DestroyOnExit::from_raw(2),
        DestroyOnExit::YesWithoutAutoTeardown
    );

    assert!(!DestroyOnExit::No.destroys_heaps());
    assert!(DestroyOnExit::Yes.destroys_heaps());
    assert!(DestroyOnExit::YesWithoutAutoTeardown.destroys_heaps());
    assert!(!DestroyOnExit::Yes.skips_auto_teardown());
    assert!(DestroyOnExit::YesWithoutAutoTeardown.skips_auto_teardown());
}

#[test]
fn huge_alignment_starts_above_the_overallocation_limit() {
    use crate::allocator::config::PAGE_MAX_OVERALLOC_ALIGN;
    let at_limit = Alignment::new(PAGE_MAX_OVERALLOC_ALIGN).unwrap();
    let above = Alignment::new(PAGE_MAX_OVERALLOC_ALIGN * 2).unwrap();
    assert_eq!(HugeAlignment::new(Alignment::new(8).unwrap()), None);
    assert_eq!(HugeAlignment::new(at_limit), None);
    assert_eq!(
        HugeAlignment::new(above).map(HugeAlignment::get),
        Some(above)
    );
}
