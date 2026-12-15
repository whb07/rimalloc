use super::*;

#[test]
fn guarded_sampler_clamps_inverted_size_bounds() {
    let sampler = GuardedSampler::from_clamped(64, 32, 7, 1);
    assert!(sampler.contains_size(64));
    assert!(!sampler.contains_size(63));
    assert!(!sampler.contains_size(65));
}

#[test]
fn guarded_sampler_disabled_never_requests_mutation() {
    for size in [0, 1, 64, 4096, usize::MAX] {
        let decision = GuardedSampler::DISABLED.decide(size);
        assert_eq!(decision, GuardedDecision::SkipUnchanged);
        assert_eq!(decision.next_sample_count(), None);
        assert!(!decision.is_guarded());
    }
}

#[test]
fn guarded_decision_decrements_and_skips_until_count_expires() {
    let decision = GuardedSampler::from_clamped(64, 128, 7, 3).decide(96);
    assert_eq!(
        decision,
        GuardedDecision::SkipAndUpdate {
            next_sample_count: 2,
        }
    );
    assert!(!decision.is_guarded());
}

#[test]
fn guarded_decision_uses_guarded_when_count_expires_in_range() {
    let decision = GuardedSampler::from_clamped(64, 128, 7, 1).decide(96);
    assert_eq!(
        decision,
        GuardedDecision::UseGuarded {
            next_sample_count: 7,
        }
    );
    assert_eq!(decision.next_sample_count(), Some(7));
    assert!(decision.is_guarded());
}

#[test]
fn guarded_decision_resets_to_one_when_count_expires_out_of_range() {
    let decision = GuardedSampler::from_clamped(64, 128, 7, 1).decide(129);
    assert_eq!(
        decision,
        GuardedDecision::SkipAndUpdate {
            next_sample_count: 1,
        }
    );
    assert!(!decision.is_guarded());
}

#[test]
fn guarded_decision_leaves_count_unchanged_when_disabled_out_of_range() {
    let decision = GuardedSampler::from_clamped(64, 128, 0, 1).decide(129);
    assert_eq!(decision, GuardedDecision::SkipUnchanged);
    assert_eq!(decision.next_sample_count(), None);
    assert!(!decision.is_guarded());
}
