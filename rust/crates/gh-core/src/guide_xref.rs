//! Guide providers and their pins in the canonical map coordinate system.

use crate::cross_map_import::HoyolabPointLite;
use crate::map_bridge::{CategoryRegistry, MatchOptions, normalize_text_key};
use crate::nav_controller::NavPin;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum GuideSource {
    HoyoLab,
    AppSample,
    Kongying,
}

impl GuideSource {
    pub const ALL: [Self; 3] = [Self::HoyoLab, Self::AppSample, Self::Kongying];

    pub fn of_pin_id(id: &str) -> Option<Self> {
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
            Some(Self::HoyoLab)
        } else {
            [Self::AppSample, Self::Kongying]
                .into_iter()
                .find(|source| id.starts_with(source.prefix()))
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Self::HoyoLab => "",
            Self::AppSample => "appsample:",
            Self::Kongying => "kongying:",
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            Self::HoyoLab => "HoYoLAB",
            Self::AppSample => "AppSample",
            Self::Kongying => "Kongying",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Counterpart {
    pub id: String,
    pub dist: f64,
    pub ambiguous: bool,
}

fn resolve_category(pin: &NavPin, reg: &CategoryRegistry) -> Option<String> {
    let name = (!pin.category.is_empty()).then_some(pin.category.as_str());
    match GuideSource::of_pin_id(&pin.id) {
        Some(GuideSource::HoyoLab) => {
            reg.resolve_target_category(None, None, name, None, pin.label_id)
        }
        Some(GuideSource::AppSample) => {
            // NavPin carries the numeric part of AppSample's `oNN` code.
            let code = pin.label_id.map(|n| format!("o{n}"));
            reg.resolve_target_category(None, code.as_deref().or(name), name, None, None)
        }
        Some(GuideSource::Kongying) => reg
            .resolve_target_category(None, None, name, None, None)
            .or_else(|| {
                // An objective title ("defeat monsters") may only name the chest in its guide.
                let mut rewards =
                    pin.description
                        .match_indices("解锁【")
                        .filter_map(|(i, token)| {
                            let (reward, _) =
                                pin.description[i + token.len()..].split_once('】')?;
                            reg.resolve_target_category(None, None, Some(reward), None, None)
                                .filter(|category| category.ends_with("_chest"))
                        });
                let first = rewards.next()?;
                rewards.all(|reward| reward == first).then_some(first)
            }),
        None => reg.resolve_target_category(None, None, name, None, None),
    }
}

fn known_floor(pin: &NavPin) -> Option<&str> {
    // Same unknown sentinels as map_bridge::normalize_floor_id, without allocating.
    let floor = pin.floor_id.as_deref()?.trim();
    (!["", "0", "none", "null"]
        .iter()
        .any(|token| floor.eq_ignore_ascii_case(token)))
    .then_some(floor)
}

fn layers_compatible(target: &NavPin, candidate: &NavPin) -> bool {
    target.is_underground == candidate.is_underground
        && known_floor(target)
            .zip(known_floor(candidate))
            .is_none_or(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Find the closest eligible pin in canonical coordinates, breaking ties by ID.
/// The second eligible distance controls ambiguity; anchor targets are exempt.
pub fn find_counterpart(
    target: &NavPin,
    candidates: &[NavPin],
    reg: &CategoryRegistry,
    opts: MatchOptions,
) -> Option<Counterpart> {
    if !target.lat.is_finite()
        || !target.lng.is_finite()
        || opts.max_dist.is_nan()
        || opts.max_dist < 0.0
    {
        return None;
    }
    let target_cat = resolve_category(target, reg);
    let anchor = reg.is_calibration_anchor(target_cat.as_deref());
    let mut target_text = None;
    let mut best: Option<(f64, &str)> = None;
    let mut second: Option<f64> = None;
    for candidate in candidates {
        if candidate.id == target.id || candidate.map_id != target.map_id {
            continue;
        }
        let dist = (target.lng - candidate.lng).hypot(target.lat - candidate.lat);
        if !dist.is_finite() || dist > opts.max_dist || !layers_compatible(target, candidate) {
            continue;
        }
        if !anchor {
            let candidate_cat = resolve_category(candidate, reg);
            let same_category = match (&target_cat, &candidate_cat) {
                (Some(a), Some(b)) => a == b,
                _ => {
                    let a = target_text.get_or_insert_with(|| normalize_text_key(&target.category));
                    !a.is_empty() && *a == normalize_text_key(&candidate.category)
                }
            };
            if !same_category {
                continue;
            }
        }
        let hit = (dist, candidate.id.as_str());
        if best.is_none_or(|previous| hit < previous) {
            second = best.replace(hit).map(|previous| previous.0);
        } else {
            second = Some(second.map_or(dist, |d| d.min(dist)));
        }
    }
    let (dist, id) = best?;
    // Same predicate as map_bridge::match_pins_one_to_one, but only eligible
    // pins in this scan can be the runner-up.
    let ambiguous = !anchor
        && second
            .is_some_and(|d2| d2 <= dist * opts.ambiguity_ratio || d2 < opts.ambiguity_abs_dist);
    Some(Counterpart {
        id: id.to_owned(),
        dist,
        ambiguous,
    })
}

/// Match against raw points from `target.map_id` without materializing distant pins.
pub fn find_hoyolab_counterpart(
    target: &NavPin,
    points: &[HoyolabPointLite],
    reg: &CategoryRegistry,
    opts: MatchOptions,
) -> Option<Counterpart> {
    // Leave rounding room at the boundary; the original hypot still decides eligibility.
    let bound = opts.max_dist.next_up();
    let nearby: Vec<_> = points
        .iter()
        .filter(|p| (target.lng - p.x_pos).abs() <= bound && (target.lat - p.y_pos).abs() <= bound)
        .map(|p| hoyolab_point_to_pin(p, target.map_id))
        .collect();
    find_counterpart(target, &nearby, reg, opts)
}

pub fn hoyolab_point_to_pin(p: &HoyolabPointLite, map_id: i32) -> NavPin {
    NavPin {
        id: p.id.to_string(),
        map_id,
        lat: p.y_pos,
        lng: p.x_pos,
        label_id: Some(p.label_id),
        category: p.label_name.clone(),
        is_underground: p.is_underground(),
        floor_id: p.floor_id.map(|floor| floor.to_string()),
        ..NavPin::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map_bridge::{AxisAffine, CanonicalPin, TargetPin, match_pins_one_to_one};
    use GuideSource::{AppSample, HoyoLab, Kongying};

    fn batch_match(target: &NavPin, candidates: &[NavPin], reg: &CategoryRegistry) -> Option<bool> {
        let mut source = CanonicalPin::new(
            100,
            i64::from(target.map_id),
            17,
            "mint",
            target.lng,
            target.lat,
        );
        source.floor_id = target.floor_id.clone();
        source.is_underground = target.is_underground;
        let batch: Vec<_> = candidates
            .iter()
            .map(|p| {
                let mut pin = TargetPin::new(p.id.clone(), p.lng, p.lat);
                pin.category_name = Some(p.category.clone());
                pin.map_id = Some(i64::from(p.map_id));
                pin.floor_id = p.floor_id.clone();
                pin.is_underground = Some(p.is_underground);
                pin
            })
            .collect();
        let identity = AxisAffine {
            ax: 1.0,
            bx: 0.0,
            cy: 1.0,
            dy: 0.0,
            map_id: Some(2),
            rmse: 0.0,
            max_residual: 0.0,
            anchor_count: 0,
            source: String::new(),
        };
        match_pins_one_to_one(
            &[source],
            &batch,
            &identity,
            MatchOptions::default(),
            Some(reg),
            None,
        )
        .unwrap()
        .matched
        .first()
        .map(|m| m.is_ambiguous)
    }

    #[test]
    fn guide_xref_ambiguity_predicate_matches_batch_on_eligible_runners_up() {
        let reg = registry();
        let opts = MatchOptions::default();
        let target = mint("100", 0.0);
        for (d1, d2, expected) in [
            (2.0, 5.0, true),
            (2.0, 6.0, false),
            (10.0, 15.0, true),
            (7.0, 11.0, false),
            (0.0, 0.0, true),
        ] {
            let candidates = [mint("200", d1), mint("300", d2)];
            assert_eq!(batch_match(&target, &candidates, &reg), Some(expected));
            assert_eq!(
                find_counterpart(&target, &candidates, &reg, opts)
                    .unwrap()
                    .ambiguous,
                expected,
                "d1={d1}, d2={d2}"
            );
        }
        let outside = [mint("200", 11.0), mint("300", 16.0)];
        assert!(
            !find_counterpart(&target, &outside, &reg, opts)
                .unwrap()
                .ambiguous
        );
    }

    #[test]
    fn guide_xref_anchor_ignores_category_and_ambiguity_but_not_map_or_layer() {
        let reg = registry();
        let target = NavPin {
            label_id: Some(42),
            category: String::new(),
            ..mint("100", 0.0)
        };
        let candidates = [
            NavPin {
                map_id: 3,
                ..mint("other map", 0.0)
            },
            NavPin {
                is_underground: true,
                ..mint("other layer", 0.0)
            },
            mint("200", 1.5),
            NavPin {
                category: String::new(),
                ..mint("300", 1.0)
            },
        ];
        assert_eq!(
            find_counterpart(&target, &candidates, &reg, MatchOptions::default()),
            Some(Counterpart {
                id: "300".into(),
                dist: 1.0,
                ambiguous: false,
            })
        );
    }

    #[test]
    fn guide_xref_layer_rules_match_batch_for_navpin_fields() {
        let reg = registry();
        let opts = MatchOptions::default();
        for left_floor in [
            None,
            Some(" B2 "),
            Some("null"),
            Some("0"),
            Some("none"),
            Some(""),
        ] {
            for right_floor in [None, Some("b2"), Some("B3")] {
                for left_ug in [false, true] {
                    for right_ug in [false, true] {
                        let target = NavPin {
                            floor_id: left_floor.map(str::to_owned),
                            is_underground: left_ug,
                            ..mint("100", 0.0)
                        };
                        let candidates = [NavPin {
                            floor_id: right_floor.map(str::to_owned),
                            is_underground: right_ug,
                            ..mint("200", 1.0)
                        }];
                        assert_eq!(
                            find_counterpart(&target, &candidates, &reg, opts).is_some(),
                            batch_match(&target, &candidates, &reg).is_some(),
                            "{left_floor:?}, {right_floor:?}, {left_ug}, {right_ug}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn guide_xref_resolves_aliases_using_each_provider_label_namespace() {
        let reg = registry();
        let opts = MatchOptions::default();
        let hoyo = NavPin {
            label_id: Some(17),
            category: "Localized HoYoLAB text".into(),
            ..mint("100", 0.0)
        };
        let app = NavPin {
            label_id: Some(23),
            category: "Localized AppSample text".into(),
            ..mint("appsample:200", 1.0)
        };
        let ky = NavPin {
            label_id: Some(23),
            category: "KY mint".into(),
            ..mint("kongying:300", 2.0)
        };
        for (target, candidate) in [(&hoyo, &app), (&app, &hoyo), (&ky, &hoyo), (&app, &ky)] {
            let candidates = [
                NavPin {
                    lng: target.lng,
                    label_id: None,
                    category: "berry".into(),
                    ..mint("decoy", 0.0)
                },
                candidate.clone(),
            ];
            assert_eq!(
                find_counterpart(target, &candidates, &reg, opts)
                    .unwrap()
                    .id,
                candidate.id
            );
        }
    }

    #[test]
    fn guide_xref_matches_kongying_objective_title_to_chest_reward() {
        // Kongying guest pin 1288 (provider fixture) and HoYoLAB point 2129.
        let kongying = NavPin {
            id: "kongying:1288".into(),
            category: "击败魔物".into(),
            description: "在此处击败【丘丘人】解锁【精致的宝箱】".into(),
            map_id: 2,
            lat: 243.03416172185507,
            lng: -155.67105709592437,
            ..Default::default()
        };
        let hoyo = NavPin {
            id: "2129".into(),
            label_id: Some(44),
            category: "Exquisite Chest".into(),
            map_id: 2,
            lat: 235.00148487165234,
            lng: -152.0,
            ..Default::default()
        };
        let decoy = NavPin {
            id: "4095".into(),
            label_id: Some(55),
            category: "Hilichurl".into(),
            lat: 239.3813864499698,
            lng: -152.89926225455383,
            ..hoyo.clone()
        };
        let reg = CategoryRegistry::embedded();
        let opts = MatchOptions::default();
        assert_eq!(
            find_counterpart(&kongying, &[decoy, hoyo.clone()], reg, opts).map(|p| p.id),
            Some(hoyo.id.clone()),
        );
        assert_eq!(
            find_counterpart(&hoyo, std::slice::from_ref(&kongying), reg, opts).map(|p| p.id),
            Some(kongying.id),
        );
    }

    #[test]
    fn guide_xref_fallback_requires_nonempty_normalized_categories() {
        let reg = registry();
        let opts = MatchOptions {
            allow_name_fallback: false,
            ..MatchOptions::default()
        };
        let target = NavPin {
            category: "  Exotic-Mint_01  ".into(),
            ..mint("100", 0.0)
        };
        let mut candidates = [NavPin {
            category: "exotic/mint 01".into(),
            ..mint("200", 1.0)
        }];
        assert!(find_counterpart(&target, &candidates, &reg, opts).is_some());
        candidates[0].category = "Exotic Mint 02".into();
        assert_eq!(find_counterpart(&target, &candidates, &reg, opts), None);
        candidates[0].category.clear();
        let target = NavPin {
            category: " /- _ ".into(),
            ..target
        };
        assert_eq!(find_counterpart(&target, &candidates, &reg, opts), None);
    }

    #[test]
    fn guide_xref_skips_nonfinite_coordinates() {
        let reg = registry();
        let opts = MatchOptions {
            max_dist: f64::INFINITY,
            ..MatchOptions::default()
        };
        let good = mint("200", 4.0);
        for bad_coord in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bad = NavPin {
                lat: bad_coord,
                ..mint("100", 0.0)
            };
            assert_eq!(
                find_counterpart(&bad, std::slice::from_ref(&good), &reg, opts),
                None
            );
            assert_eq!(find_counterpart(&good, &[bad], &reg, opts), None);
        }
    }

    #[test]
    fn guide_xref_adding_ineligible_pins_preserves_the_result() {
        let reg = registry();
        let opts = MatchOptions::default();
        let mut seed = 0xBAD5EED_u64;
        for trial in 0..128 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let x = f64::from((seed >> 32) as u32 % 10);
            let target = mint("100", x);
            let good = mint("200", x + 2.0);
            let bad = mint("300", x + 1.0);
            let mut candidates = vec![good];
            let want = find_counterpart(&target, &candidates, &reg, opts);
            candidates.extend([
                NavPin {
                    map_id: 3,
                    ..bad.clone()
                },
                NavPin {
                    is_underground: true,
                    ..bad.clone()
                },
                NavPin {
                    category: "berry".into(),
                    ..bad.clone()
                },
                NavPin {
                    lng: x + 16.0,
                    ..bad
                },
            ]);
            assert_eq!(
                find_counterpart(&target, &candidates, &reg, opts),
                want,
                "trial {trial}"
            );
        }
    }

    fn registry() -> CategoryRegistry {
        CategoryRegistry::from_json_str(
            r#"{"categories": {
            "mint": {"hoyolab_label_ids":[17],"appsample_code":"o23","kongying_names":["KY mint"]},
            "berry": {"hoyolab_label_ids":[23]},
            "waypoint": {"hoyolab_label_ids":[42],"is_calibration_anchor":true}
        }}"#,
        )
        .unwrap()
    }

    fn mint(id: &str, x: f64) -> NavPin {
        NavPin {
            id: id.into(),
            lng: x,
            category: "mint".into(),
            ..NavPin::default()
        }
    }

    #[test]
    fn guide_xref_distance_boundary_is_inclusive() {
        let target = mint("100", 0.0);
        let reg = registry();
        let opts = MatchOptions::default();
        let at_limit = NavPin {
            lat: 12.0,
            ..mint("200", 9.0)
        };
        assert_eq!(
            find_counterpart(&target, &[at_limit], &reg, opts),
            Some(Counterpart {
                id: "200".into(),
                dist: 15.0,
                ambiguous: false,
            })
        );
        assert_eq!(
            find_counterpart(&target, &[mint("200", 15.0001)], &reg, opts),
            None
        );
        assert_eq!(find_counterpart(&target, &[], &reg, opts), None);
    }

    #[test]
    fn guide_xref_zero_radius_still_excludes_self() {
        let reg = registry();
        let target = mint("100", 0.0);
        let opts = MatchOptions {
            max_dist: 0.0,
            ..MatchOptions::default()
        };
        let non_exact = mint("200", 1e-300);
        assert_eq!(
            find_counterpart(&target, &[target.clone(), non_exact], &reg, opts),
            None
        );
        assert_eq!(
            find_counterpart(&target, &[target.clone(), mint("300", 0.0)], &reg, opts)
                .unwrap()
                .id,
            "300"
        );
    }

    #[test]
    fn guide_xref_nearest_ties_permutation_and_removal() {
        let reg = registry();
        let target = mint("100", 0.0);
        let opts = MatchOptions::default();
        let mut seed = 0xC0FFEE_u64;
        let mut sample = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 32) as usize) % n
        };
        for trial in 0..256 {
            let mut candidates: Vec<_> = (0..12)
                .map(|i| mint(&format!("kongying:{i}"), sample(24) as f64 / 2.0))
                .collect();
            let want = candidates
                .iter()
                .min_by(|a, b| a.lng.total_cmp(&b.lng).then(a.id.cmp(&b.id)))
                .unwrap();
            let got = find_counterpart(&target, &candidates, &reg, opts).unwrap();
            assert_eq!((&got.id, got.dist), (&want.id, want.lng), "trial {trial}");
            for i in (1..candidates.len()).rev() {
                candidates.swap(i, sample(i + 1));
            }
            assert_eq!(
                find_counterpart(&target, &candidates, &reg, opts),
                Some(got.clone()),
                "trial {trial}"
            );
            for (i, candidate) in candidates.iter().enumerate() {
                if candidate.id != got.id {
                    let mut subset = candidates.clone();
                    subset.remove(i);
                    let reduced = find_counterpart(&target, &subset, &reg, opts).unwrap();
                    assert_eq!(
                        (reduced.id.as_str(), reduced.dist),
                        (got.id.as_str(), got.dist),
                        "trial {trial}"
                    );
                    assert!(!reduced.ambiguous || got.ambiguous, "trial {trial}");
                }
            }
        }
    }

    fn seeded_hoyolab_points(n: usize) -> Vec<HoyolabPointLite> {
        let mut seed = 0xC0FFEE_u64;
        let mut coord = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            f64::from((seed >> 32) as u32 % 16_000) - 8_000.0
        };
        let names: Vec<_> = (0..298)
            .map(|i| format!("Synthetic category {i}"))
            .collect();
        (0..n as i64)
            .map(|i| {
                let (x_pos, y_pos) = match i {
                    0 => (1.0, 0.0),
                    1 => (2.0, 0.0),
                    // Include local decoys so the scan exercises category resolution.
                    _ if i % 1000 == 0 => (3.0, (i % 7) as f64),
                    _ => (coord(), coord()),
                };
                let (label_id, label_name) = if i < 2 {
                    (17, "Common Chest".to_owned())
                } else {
                    let category = i % 298;
                    (100_000 + category, names[category as usize].clone())
                };
                HoyolabPointLite {
                    id: 100_000 + i,
                    label_id,
                    x_pos,
                    y_pos,
                    group_id: None,
                    floor_id: (i % 10 == 9).then_some(4),
                    label_name,
                    is_puzzle_chest: false,
                }
            })
            .collect()
    }

    #[test]
    fn guide_xref_hoyolab_prefilter_matches_full_conversion() {
        let reg = CategoryRegistry::embedded();
        let mut points = seeded_hoyolab_points(2048);
        let template = points[0].clone();
        points.extend(
            [
                (3, 12.0, 9.0),
                (20, 12.0, 9.0),
                (4, 12.0_f64.next_up(), 9.0),
                (5, f64::NAN, 1.0),
                (6, f64::INFINITY, 0.0),
                (7, f64::MAX, f64::MAX),
                (8, f64::from_bits(1), -0.0),
            ]
            .into_iter()
            .map(|(id, x_pos, y_pos)| HoyolabPointLite {
                id,
                x_pos,
                y_pos,
                ..template.clone()
            }),
        );
        for map_id in [2, 34] {
            let target = NavPin {
                id: "100000".into(),
                map_id,
                category: "Common Chest".into(),
                label_id: Some(17),
                ..Default::default()
            };
            let full: Vec<_> = points
                .iter()
                .map(|p| hoyolab_point_to_pin(p, map_id))
                .collect();
            for target in std::iter::once(target)
                .chain(full.iter().step_by(29).cloned())
                .chain(full.iter().rev().take(7).cloned())
            {
                for max_dist in [0.0, 2.0, 15.0, f64::INFINITY, f64::NAN, -1.0] {
                    let opts = MatchOptions {
                        max_dist,
                        ..MatchOptions::default()
                    };
                    let bits = |hit: Counterpart| (hit.id, hit.dist.to_bits(), hit.ambiguous);
                    assert_eq!(
                        find_hoyolab_counterpart(&target, &points, reg, opts).map(bits),
                        find_counterpart(&target, &full, reg, opts).map(bits),
                        "id={} radius={max_dist}",
                        target.id,
                    );
                }
            }
        }
        // Force an inclusive-radius tie, with the winning ID later in the input.
        let tied = &points[2048..2050];
        let target = NavPin {
            map_id: 2,
            category: "Common Chest".into(),
            ..mint("kongying:0", 0.0)
        };
        let opts = MatchOptions::default();
        let full: Vec<_> = tied.iter().map(|p| hoyolab_point_to_pin(p, 2)).collect();
        let hit = find_hoyolab_counterpart(&target, tied, reg, opts).unwrap();
        assert_eq!(hit.id, "20");
        assert!(hit.ambiguous);
        assert_eq!(Some(hit), find_counterpart(&target, &full, reg, opts));
    }

    #[test]
    #[ignore = "release benchmark; run with --ignored --nocapture --test-threads=1"]
    fn bench_guide_xref_hoyolab() {
        use std::{hint::black_box, time::Instant};

        let registry = CategoryRegistry::embedded();
        let target = NavPin {
            map_id: 2,
            category: "Common Chest".into(),
            ..mint("kongying:0", 0.0)
        };
        let opts = MatchOptions::default();
        for n in [6_000, 20_000, 50_000, 100_000] {
            let points = seeded_hoyolab_points(n);
            let convert = || {
                black_box(&points)
                    .iter()
                    .map(|p| hoyolab_point_to_pin(p, target.map_id))
                    .collect::<Vec<_>>()
            };
            let scan = |pins: &[NavPin]| {
                find_counterpart(black_box(&target), black_box(pins), registry, opts)
            };
            let raw =
                || find_hoyolab_counterpart(black_box(&target), black_box(&points), registry, opts);
            let pins = convert();
            assert_eq!(scan(&pins).unwrap().id, "100000");
            assert_eq!(scan(&pins), raw());
            for _ in 0..5 {
                black_box(scan(&convert()));
                black_box(scan(&pins));
                black_box(raw());
            }
            // Pair old and new on the same inputs, rotating order to reduce timing drift.
            let mut cases = [
                ("old convert", [0; 31]),
                ("old cold", [0; 31]),
                ("old warm", [0; 31]),
                ("new raw", [0; 31]),
            ];
            for i in 0..31 {
                for offset in 0..cases.len() {
                    let case = (i + offset) % cases.len();
                    let start = Instant::now();
                    let elapsed = match case {
                        0 | 1 => {
                            let new_pins = convert();
                            let converted = start.elapsed();
                            black_box(scan(&new_pins));
                            if case == 0 {
                                converted
                            } else {
                                start.elapsed()
                            }
                        }
                        2 => {
                            black_box(scan(&pins));
                            start.elapsed()
                        }
                        _ => {
                            black_box(raw());
                            start.elapsed()
                        }
                    };
                    cases[case].1[i] = elapsed.as_nanos();
                }
            }
            for (label, mut samples) in cases {
                samples.sort_unstable();
                println!(
                    "hoyolab {n:>6} {label:>7}: median={} ns min={} ns",
                    samples[samples.len() / 2],
                    samples[0],
                );
            }
        }
    }

    #[test]
    #[ignore = "synthetic timing guard; run with --profile cv-bench"]
    fn guide_xref_timing_budget() {
        use std::{
            hint::black_box,
            time::{Duration, Instant},
        };
        let reg = registry();
        let target = mint("appsample:0", 0.0);
        let opts = MatchOptions::default();
        let points: Vec<_> = (1..=6000)
            .map(|id| HoyolabPointLite {
                id,
                label_id: 17,
                x_pos: (id % 80) as f64 * 8.0,
                y_pos: (id / 80) as f64 * 8.0,
                group_id: None,
                floor_id: None,
                label_name: "Mint".to_owned(),
                is_puzzle_chest: false,
            })
            .collect();
        let mut pins = Vec::new();
        let start = Instant::now();
        for _ in 0..32_u32 {
            pins = black_box(&points)
                .iter()
                .map(|p| hoyolab_point_to_pin(p, 2))
                .collect();
            black_box(&pins);
        }
        let elapsed = start.elapsed() / 32;
        assert!(
            elapsed < Duration::from_millis(5),
            "6000-point conversion: {elapsed:?}"
        );

        let browser: Vec<_> = (0..60)
            .map(|i| mint(&format!("kongying:{i}"), f64::from(i) / 2.0))
            .collect();
        let clustered: Vec<_> = (0..500)
            .map(|i| mint(&format!("kongying:{i}"), f64::from(i % 30) / 2.0))
            .collect();
        for candidates in [&pins[..], &browser, &clustered] {
            let start = Instant::now();
            for _ in 0..128_u32 {
                black_box(find_counterpart(
                    black_box(&target),
                    black_box(candidates),
                    &reg,
                    opts,
                ));
            }
            let elapsed = start.elapsed() / 128;
            assert!(
                elapsed < Duration::from_millis(1),
                "{}-pin lookup: {elapsed:?}",
                candidates.len()
            );
        }
    }

    #[test]
    fn guide_sources_follow_pin_id_conventions() {
        assert_eq!(GuideSource::ALL, [HoyoLab, AppSample, Kongying]);
        for (source, id, prefix, display) in [
            (HoyoLab, "010", "", "HoYoLAB"),
            (AppSample, "appsample:7", "appsample:", "AppSample"),
            (Kongying, "kongying:abc", "kongying:", "Kongying"),
        ] {
            assert_eq!(GuideSource::of_pin_id(id), Some(source));
            assert_eq!(source.prefix(), prefix);
            assert_eq!(source.display(), display);
        }
        for id in ["", "-12", "１２", " 12", "appsample", "unknown:7"] {
            assert_eq!(GuideSource::of_pin_id(id), None);
        }
    }

    #[test]
    fn guide_hoyolab_point_carries_match_fields_in_canonical_axes() {
        let mut p = HoyolabPointLite {
            id: 501,
            label_id: 17,
            x_pos: -3.0,
            y_pos: 12.0,
            group_id: Some(19),
            floor_id: Some(4),
            label_name: "Mint".to_owned(),
            is_puzzle_chest: false,
        };
        assert_eq!(
            hoyolab_point_to_pin(&p, 34),
            NavPin {
                id: "501".into(),
                map_id: 34,
                lat: 12.0,
                lng: -3.0,
                label_id: Some(17),
                category: "Mint".into(),
                floor_id: Some("4".into()),
                is_underground: true,
                ..NavPin::default()
            }
        );
        p.floor_id = None;
        let surface = hoyolab_point_to_pin(&p, 34);
        assert!(!surface.is_underground);
        assert_eq!(surface.floor_id, None);
    }
}
