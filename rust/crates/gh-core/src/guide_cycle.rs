//! Pure guide-source cycling and flash intents.

use crate::guide_xref::GuideSource;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Avail {
    Yes,
    No,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CycleState {
    pub native: GuideSource,
    pub current: GuideSource,
}

pub type AvailMap = [Avail; 3];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlashIntent {
    Switched {
        source: GuideSource,
        index: usize,
        total: usize,
    },
    Pending {
        source: GuideSource,
    },
    NoneAvailable {
        tried: GuideSource,
    },
    NoGuide {
        source: GuideSource,
    },
}

fn availability(native: GuideSource, source: GuideSource, a: &AvailMap) -> Avail {
    if source == native {
        Avail::Yes
    } else {
        a[source as usize]
    }
}

/// Move to the first non-unavailable source after the current one.
pub fn cycle_next(s: CycleState, a: &AvailMap) -> (CycleState, FlashIntent) {
    let len = GuideSource::ALL.len();
    let first = (s.current as usize + 1) % len;
    for offset in 0..len - 1 {
        let source = GuideSource::ALL[(first + offset) % len];
        let intent = match availability(s.native, source, a) {
            Avail::No => continue,
            Avail::Unknown => FlashIntent::Pending { source },
            Avail::Yes => {
                let (index, total) = badge_position(s.native, source, a);
                FlashIntent::Switched {
                    source,
                    index,
                    total,
                }
            }
        };
        return (
            CycleState {
                current: source,
                ..s
            },
            intent,
        );
    }
    (
        s,
        FlashIntent::NoneAvailable {
            tried: GuideSource::ALL[first],
        },
    )
}

/// Ignore stale results; a failed current lookup sends the guide back to native.
pub fn cycle_resolved(
    s: CycleState,
    src: GuideSource,
    found: bool,
) -> (CycleState, Option<FlashIntent>) {
    if found || s.current != src {
        return (s, None);
    }
    (
        CycleState {
            current: s.native,
            ..s
        },
        Some(FlashIntent::NoGuide { source: src }),
    )
}

/// One-based rank among non-`No` sources. For an unavailable current source,
/// use the native guide's rank.
pub fn badge_position(native: GuideSource, current: GuideSource, a: &AvailMap) -> (usize, usize) {
    let current = if availability(native, current, a) == Avail::No {
        native
    } else {
        current
    };
    let mut total = 0;
    let mut index = 0;
    for source in GuideSource::ALL {
        if availability(native, source, a) != Avail::No {
            total += 1;
            if source == current {
                index = total;
            }
        }
    }
    (index, total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use GuideSource::{AppSample, HoyoLab, Kongying};

    #[test]
    fn guide_cycle_skips_no_then_wraps_to_native_even_if_marked_no() {
        let a = [Avail::No, Avail::No, Avail::Yes];
        let start = CycleState {
            native: HoyoLab,
            current: HoyoLab,
        };
        let (s, intent) = cycle_next(start, &a);
        assert_eq!(
            s,
            CycleState {
                current: Kongying,
                ..start
            }
        );
        assert_eq!(
            intent,
            FlashIntent::Switched {
                source: Kongying,
                index: 2,
                total: 2
            }
        );
        assert_eq!(
            cycle_next(s, &a),
            (
                start,
                FlashIntent::Switched {
                    source: HoyoLab,
                    index: 1,
                    total: 2
                }
            )
        );
    }

    #[test]
    fn guide_cycle_resolution_only_reverts_a_current_failure() {
        let s = CycleState {
            native: Kongying,
            current: AppSample,
        };
        assert_eq!(cycle_resolved(s, AppSample, true), (s, None));
        assert_eq!(cycle_resolved(s, HoyoLab, false), (s, None));
        let reverted = CycleState {
            current: Kongying,
            ..s
        };
        assert_eq!(
            cycle_resolved(s, AppSample, false),
            (reverted, Some(FlashIntent::NoGuide { source: AppSample }))
        );
        assert_eq!(cycle_resolved(reverted, AppSample, false), (reverted, None));
    }

    #[test]
    fn guide_cycle_exhaustive_availability_and_periods() {
        let values = [Avail::Yes, Avail::No, Avail::Unknown];
        let rings = [
            (HoyoLab, [AppSample, Kongying]),
            (AppSample, [Kongying, HoyoLab]),
            (Kongying, [HoyoLab, AppSample]),
        ];
        for (current, after) in rings {
            for native in GuideSource::ALL {
                for a0 in values {
                    for a1 in values {
                        for a2 in values {
                            let a = [a0, a1, a2];
                            let s = CycleState { native, current };
                            let reachable: Vec<_> = GuideSource::ALL
                                .into_iter()
                                .filter(|&src| src == native || a[src as usize] != Avail::No)
                                .collect();
                            let rank = |src| reachable.iter().position(|&x| x == src).unwrap() + 1;
                            let total = reachable.len();
                            let (next, intent) = cycle_next(s, &a);
                            assert_eq!(next.native, native);
                            if let Some(src) = after.into_iter().find(|src| reachable.contains(src))
                            {
                                assert_eq!(next.current, src);
                                assert_eq!(
                                    intent,
                                    if src != native && a[src as usize] == Avail::Unknown {
                                        FlashIntent::Pending { source: src }
                                    } else {
                                        FlashIntent::Switched {
                                            source: src,
                                            index: rank(src),
                                            total,
                                        }
                                    }
                                );
                            } else {
                                assert_eq!(
                                    (next, intent),
                                    (s, FlashIntent::NoneAvailable { tried: after[0] })
                                );
                            }
                            if reachable.contains(&current) {
                                assert_eq!(
                                    badge_position(native, current, &a),
                                    (rank(current), total)
                                );
                                let mut state = s;
                                for step in 1..=total {
                                    state = cycle_next(state, &a).0;
                                    assert_eq!(
                                        state.current,
                                        reachable[(rank(current) - 1 + step) % total]
                                    );
                                }
                            } else {
                                assert_eq!(
                                    badge_position(native, current, &a),
                                    (rank(native), total)
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
