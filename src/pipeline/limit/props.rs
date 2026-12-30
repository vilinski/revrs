//! Properties of the quota recovery on random input: reviews larger than the model can exhaust, and
//! the reset times that providers write.

use super::model::{RUNNERS, Review, Step};
use super::*;
use crate::check::parse_reset_at;
use crate::util::parse_duration;
use proptest::prelude::*;
use proptest::sample::{Index, subsequence};
use stateright::{Expectation, Model};

fn policy() -> impl Strategy<Value = OnLimit> {
    prop_oneof![Just(OnLimit::Fail), Just(OnLimit::Fallback), Just(OnLimit::Wait), Just(OnLimit::Auto)]
}

fn review() -> impl Strategy<Value = Review> {
    let groups = 0..RUNNERS.len();
    let candidates = subsequence(groups.clone().collect::<Vec<_>>(), 0..=RUNNERS.len()).prop_shuffle();
    let resets = prop::collection::vec(prop::option::of(1..40_000_000u64), 1..4);
    (policy(), 0..30_000_000u64, 0..4usize, prop::collection::vec(groups, 1..6), candidates, resets)
        .prop_map(|(policy, max_wait, cap, starts, candidates, resets)| Review::new(policy, max_wait, cap, &starts, &candidates, &resets))
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// One random order of events; when the picks run out, the first possible event is next.
    #[test]
    fn a_random_review_keeps_the_rules_and_ends(review in review(), picks in prop::collection::vec(any::<Index>(), 0..80)) {
        let mut world = review.init_states().remove(0);
        let mut picks = picks.into_iter();
        let mut trace: Vec<Step> = vec![];
        loop {
            for p in review.properties().iter().filter(|p| p.expectation == Expectation::Always) {
                prop_assert!((p.condition)(&review, &world), "{} after {trace:?}: {world:?}", p.name);
            }
            let mut steps = vec![];
            review.actions(&world, &mut steps);
            let mut next: Vec<_> = steps.into_iter().filter_map(|s| Some((s.clone(), review.next_state(&world, s)?))).collect();
            if next.is_empty() {
                break;
            }
            let at = picks.next().map_or(0, |p| p.index(next.len()));
            let (step, to) = next.swap_remove(at);
            trace.push(step);
            world = to;
        }
        for p in review.properties().iter().filter(|p| p.expectation == Expectation::Eventually) {
            prop_assert!((p.condition)(&review, &world), "{} after {trace:?}: {world:?}", p.name);
        }
    }

    #[test]
    fn a_wait_ends_after_the_reset_and_at_most_two_seconds_late(ahead in -10_000_000_000i64..10_000_000_000) {
        let now = Utc::now();
        let wait = wait_from(now, Some(now + chrono::Duration::milliseconds(ahead)));
        let left = Duration::from_millis(ahead.max(0) as u64);
        prop_assert!(wait > left && wait <= left + Duration::from_secs(2), "{wait:?} for {left:?}");
    }

    #[test]
    fn a_relative_reset_is_read_back(secs in 1..5_000_000u64, lead in prop_oneof![Just("Resets in "), Just("try again in "), Just("in ")]) {
        let d = Duration::from_secs(secs);
        prop_assert_eq!(parse_duration(&fmt_duration(d)), Ok(d));
        let before = Utc::now();
        let at = parse_reset_at(&format!("{lead}{}.", fmt_duration(d))).unwrap();
        prop_assert!(at >= before + d && at <= Utc::now() + d);
    }

    /// The text comes from another program, so no number in it may stop the review.
    #[test]
    fn no_reset_text_panics(
        text in prop_oneof![
            any::<String>(),
            "(resets|try again)? ?in [0-9]{1,20}(\\.[0-9]{1,3})?(h|m|s|ms)",
            "[A-Z][a-z]{2} [0-9]{1,2} at [0-9]{1,2}(:[0-9]{2})?(am|pm)",
            "(Jan|Feb|Mar|Oct|Dec) [0-9]{1,2}(st|th)?, [0-9]{4} [0-9]{1,2}:[0-9]{2} (AM|PM)",
            "[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}(:[0-9]{2})?(Z| [+-][0-9]{2}:[0-9]{2})",
        ],
    ) {
        let _ = duration_until(parse_reset_at(&text));
    }
}
