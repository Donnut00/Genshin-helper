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

pub const SWITCHABLE_SOURCES: [GuideSource; 2] = [GuideSource::HoyoLab, GuideSource::AppSample];
pub type AvailMap = [Avail; SWITCHABLE_SOURCES.len()];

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
        a.get(source as usize).copied().unwrap_or(Avail::No)
    }
}

/// Toggle between HoYoLAB and AppSample if the other source isn't known missing.
pub fn cycle_next(s: CycleState, a: &AvailMap) -> (CycleState, FlashIntent) {
    let source = match s.current {
        GuideSource::HoyoLab => GuideSource::AppSample,
        GuideSource::AppSample => GuideSource::HoyoLab,
        GuideSource::Kongying => return (s, FlashIntent::NoneAvailable { tried: s.current }),
    };
    if !SWITCHABLE_SOURCES.contains(&s.native) {
        return (s, FlashIntent::NoneAvailable { tried: s.native });
    }
    let intent = match availability(s.native, source, a) {
        Avail::No => return (s, FlashIntent::NoneAvailable { tried: source }),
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
    (
        CycleState {
            current: source,
            ..s
        },
        intent,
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
    for source in SWITCHABLE_SOURCES {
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
    fn kongying_is_not_switchable() {
        let start = CycleState {
            native: Kongying,
            current: Kongying,
        };
        assert_eq!(
            cycle_next(start, &[Avail::Yes, Avail::Yes]),
            (start, FlashIntent::NoneAvailable { tried: Kongying })
        );
    }

    #[test]
    fn guide_cycle_resolution_only_reverts_a_current_failure() {
        let s = CycleState {
            native: HoyoLab,
            current: AppSample,
        };
        assert_eq!(cycle_resolved(s, AppSample, true), (s, None));
        assert_eq!(cycle_resolved(s, HoyoLab, false), (s, None));
        let reverted = CycleState {
            current: HoyoLab,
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
        for (current, other) in [(HoyoLab, AppSample), (AppSample, HoyoLab)] {
            for native in SWITCHABLE_SOURCES {
                for a0 in values {
                    for a1 in values {
                        let a = [a0, a1];
                        let s = CycleState { native, current };
                        let reachable: Vec<_> = SWITCHABLE_SOURCES
                            .into_iter()
                            .filter(|&src| src == native || a[src as usize] != Avail::No)
                            .collect();
                        let rank = |src| reachable.iter().position(|&x| x == src).unwrap() + 1;
                        let total = reachable.len();
                        let (next, intent) = cycle_next(s, &a);
                        assert_eq!(next.native, native);
                        if reachable.contains(&other) {
                            assert_eq!(next.current, other);
                            assert_eq!(
                                intent,
                                if other != native && a[other as usize] == Avail::Unknown {
                                    FlashIntent::Pending { source: other }
                                } else {
                                    FlashIntent::Switched {
                                        source: other,
                                        index: rank(other),
                                        total,
                                    }
                                }
                            );
                        } else {
                            assert_eq!(
                                (next, intent),
                                (s, FlashIntent::NoneAvailable { tried: other })
                            );
                        }
                        if reachable.contains(&current) {
                            assert_eq!(badge_position(native, current, &a), (rank(current), total));
                            let mut state = s;
                            for step in 1..=total {
                                state = cycle_next(state, &a).0;
                                assert_eq!(
                                    state.current,
                                    reachable[(rank(current) - 1 + step) % total]
                                );
                            }
                        } else {
                            assert_eq!(badge_position(native, current, &a), (rank(native), total));
                        }
                    }
                }
            }
        }
    }
}
