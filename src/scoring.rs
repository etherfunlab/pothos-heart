//! Soft score. Pure: no I/O, no clock. Per category, the overlap coefficient
//! of the topics two people's views fall under — |A∩B| / min(|A|,|B|) —
//! because the number of topics tracks how much a person has chatted, not how
//! well they match; Jaccard would punish the newcomer with two topics. A topic
//! says what a view is about, never which side of it the person is on. Geo
//! credits the finest matching level, and only when the country matches.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use utoipa::ToSchema;

use crate::config::{Weights, CATEGORIES};

/// Finest geographic level at which two users match; present only when the country matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum GeoMatch {
    City,
    Region,
    Country,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Geo<'a> {
    pub country: Option<&'a str>,
    pub region: Option<&'a str>,
    pub city: Option<&'a str>,
}

/// A person's topics: category → the concept labels their views fall under.
pub type Topics = BTreeMap<String, Vec<String>>;

pub struct Side<'a> {
    pub topics: &'a Topics,
    pub geo: Geo<'a>,
}

/// Per-dimension scores before weighting: the topic overlap of each category
/// (0 for a category that is switched off), and for `geo` the configured
/// credit of the matched level.
#[derive(Debug, Serialize, ToSchema)]
pub struct DimScores {
    pub values: f64,
    pub love: f64,
    pub life: f64,
    pub friendship: f64,
    pub world: f64,
    pub kink: f64,
    pub taste: f64,
    pub geo: f64,
}

/// A weighted match score with its per-dimension breakdown and the shared topics behind it.
#[derive(Debug, Serialize, ToSchema)]
pub struct Scored {
    pub score: f64,
    pub scores: DimScores,
    /// Per category, the concept labels both users have a view under. Both
    /// have a view on the topic; it does not mean they hold the same view.
    pub shared_concepts: BTreeMap<String, Vec<String>>,
    pub geo_match: Option<GeoMatch>,
}

pub(crate) fn canon(s: &str) -> Option<String> {
    let c = s.trim().to_lowercase();
    (!c.is_empty()).then_some(c)
}

fn as_set(items: &[String]) -> BTreeSet<String> {
    items.iter().filter_map(|s| canon(s)).collect()
}

/// Overlap coefficient and the shared items (canonical lowercase, sorted).
pub fn overlap(a: &[String], b: &[String]) -> (f64, Vec<String>) {
    let (sa, sb) = (as_set(a), as_set(b));
    let min = sa.len().min(sb.len());
    if min == 0 {
        return (0.0, Vec::new());
    }
    let shared: Vec<String> = sa.intersection(&sb).cloned().collect();
    (shared.len() as f64 / min as f64, shared)
}

fn same(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.and_then(canon), b.and_then(canon)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Finest matching level; `None` unless the country matches on both sides.
/// A city name only counts as a city match when it is not contradicted by the
/// regions: equal regions, or at least one side without a region. Two
/// "Springfield"s in different regions fall through to `Region` / `Country`.
pub fn geo_match(a: &Geo, b: &Geo) -> Option<GeoMatch> {
    if !same(a.country, b.country) {
        return None;
    }
    let regions_differ = matches!(
        (a.region.and_then(canon), b.region.and_then(canon)),
        (Some(x), Some(y)) if x != y
    );
    if same(a.city, b.city) && !regions_differ {
        Some(GeoMatch::City)
    } else if same(a.region, b.region) {
        Some(GeoMatch::Region)
    } else {
        Some(GeoMatch::Country)
    }
}

/// Weighted mean of the seven category overlaps and the geo credit. A category
/// with weight zero is not compared at all.
pub fn score(w: &Weights, me: &Side, other: &Side) -> Scored {
    let mut overlaps = [0.0; 7];
    let mut shared_concepts = BTreeMap::new();
    let mut weighted = 0.0;
    for (i, category) in CATEGORIES.into_iter().enumerate() {
        if w.categories[i] <= 0.0 {
            continue;
        }
        let (Some(mine), Some(theirs)) = (me.topics.get(category), other.topics.get(category))
        else {
            continue;
        };
        let (oc, shared) = overlap(mine, theirs);
        overlaps[i] = oc;
        weighted += w.categories[i] * oc;
        if !shared.is_empty() {
            shared_concepts.insert(category.to_string(), shared);
        }
    }
    let gm = geo_match(&me.geo, &other.geo);
    let geo_level = match gm {
        Some(GeoMatch::City) => w.geo_levels.city,
        Some(GeoMatch::Region) => w.geo_levels.region,
        Some(GeoMatch::Country) => w.geo_levels.country,
        None => 0.0,
    };
    let [values, love, life, friendship, world, kink, taste] = overlaps;
    Scored {
        score: (weighted + w.geo * geo_level) / w.total(),
        scores: DimScores {
            values,
            love,
            life,
            friendship,
            world,
            kink,
            taste,
            geo: geo_level,
        },
        shared_concepts,
        geo_match: gm,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn overlap_is_coefficient_over_min_not_jaccard() {
        // newcomer with 2 topics vs veteran with 10, both share the 2
        let a = v(&["jazz", "hiking"]);
        let b = v(&["jazz", "hiking", "c", "d", "e", "f", "g", "h", "i", "j"]);
        let (oc, shared) = overlap(&a, &b);
        assert_eq!(oc, 1.0, "min-normalised: the newcomer is not punished");
        assert_eq!(shared, v(&["hiking", "jazz"]), "shared items, sorted");

        let (oc_rev, shared_rev) = overlap(&b, &a);
        assert_eq!(oc_rev, oc, "argument order does not change the coefficient");
        assert_eq!(
            shared_rev, shared,
            "argument order does not change shared items"
        );
    }

    #[test]
    fn overlap_dedupes_and_ignores_case_and_whitespace() {
        let a = v(&["Jazz", "jazz", " hiking "]);
        let b = v(&["JAZZ", "Tea"]);
        let (oc, shared) = overlap(&a, &b);
        // a as a set = {jazz, hiking} (2); b = {jazz, tea} (2); ∩ = {jazz}
        assert_eq!(oc, 0.5);
        assert_eq!(shared, v(&["jazz"]), "canonical lowercase form");
    }

    #[test]
    fn overlap_with_an_empty_side_is_zero() {
        assert_eq!(overlap(&[], &v(&["jazz"])).0, 0.0);
        assert_eq!(overlap(&v(&["jazz"]), &[]).0, 0.0);
        assert!(overlap(&[], &[]).1.is_empty());
    }

    #[test]
    fn geo_credits_finest_level_only_when_country_matches() {
        let sg_city = Geo {
            country: Some("SG"),
            region: None,
            city: Some("Singapore"),
        };
        let sg_city2 = Geo {
            country: Some("sg"),
            region: Some("Central"),
            city: Some("singapore"),
        };
        assert_eq!(geo_match(&sg_city, &sg_city2), Some(GeoMatch::City));

        let jp_tokyo = Geo {
            country: Some("JP"),
            region: Some("Kanto"),
            city: Some("Tokyo"),
        };
        let jp_yoko = Geo {
            country: Some("JP"),
            region: Some("Kanto"),
            city: Some("Yokohama"),
        };
        assert_eq!(geo_match(&jp_tokyo, &jp_yoko), Some(GeoMatch::Region));

        let jp_osaka = Geo {
            country: Some("JP"),
            region: Some("Kansai"),
            city: Some("Osaka"),
        };
        assert_eq!(geo_match(&jp_tokyo, &jp_osaka), Some(GeoMatch::Country));

        let us_springfield = Geo {
            country: Some("US"),
            region: None,
            city: Some("Springfield"),
        };
        let uk_springfield = Geo {
            country: Some("GB"),
            region: None,
            city: Some("Springfield"),
        };
        assert_eq!(
            geo_match(&us_springfield, &uk_springfield),
            None,
            "same city name, different country"
        );

        let no_country = Geo {
            country: None,
            region: None,
            city: Some("Singapore"),
        };
        assert_eq!(
            geo_match(&no_country, &sg_city),
            None,
            "no country ⇒ no credit"
        );
    }

    #[test]
    fn a_city_match_is_not_credited_across_conflicting_regions() {
        let springfield = |region| Geo {
            country: Some("US"),
            region,
            city: Some("Springfield"),
        };
        assert_eq!(
            geo_match(&springfield(Some("IL")), &springfield(Some("MO"))),
            Some(GeoMatch::Country),
            "same city name, different regions"
        );
        assert_eq!(
            geo_match(&springfield(Some("IL")), &springfield(None)),
            Some(GeoMatch::City),
            "an unknown region does not veto the city"
        );
        assert_eq!(
            geo_match(&springfield(None), &springfield(Some("MO"))),
            Some(GeoMatch::City)
        );
        assert_eq!(
            geo_match(&springfield(Some("il")), &springfield(Some(" IL "))),
            Some(GeoMatch::City),
            "regions compare in canonical form"
        );
    }

    fn topics(pairs: &[(&str, &[&str])]) -> Topics {
        pairs
            .iter()
            .map(|(category, labels)| (category.to_string(), v(labels)))
            .collect()
    }

    fn sg_home() -> Geo<'static> {
        Geo {
            country: Some("SG"),
            region: Some("Central"),
            city: Some("Singapore"),
        }
    }

    /// Both sides without geo, so only the topics score.
    fn score_topics(w: &Weights, mine: &Topics, theirs: &Topics) -> Scored {
        let me = Side {
            topics: mine,
            geo: Geo::default(),
        };
        let other = Side {
            topics: theirs,
            geo: Geo::default(),
        };
        score(w, &me, &other)
    }

    #[test]
    fn a_category_scores_the_overlap_coefficient_of_its_topics() {
        let mine = topics(&[("love", &["marriage", "trust"])]);
        let theirs = topics(&[("love", &["marriage"])]);
        let s = score_topics(&Weights::default(), &mine, &theirs);
        assert_eq!(s.scores.love, 1.0);
        assert_eq!(s.shared_concepts, topics(&[("love", &["marriage"])]));
    }

    #[test]
    fn a_side_without_topics_in_a_category_scores_zero_there() {
        let mine = topics(&[("love", &["marriage"]), ("kink", &["bondage"])]);
        let theirs = topics(&[("kink", &["bondage"]), ("taste", &[])]);
        let s = score_topics(&Weights::default(), &mine, &theirs);
        assert_eq!(s.scores.love, 0.0, "only one side has love topics");
        assert_eq!(s.scores.taste, 0.0, "an empty list is no topics");
        assert_eq!(s.scores.kink, 1.0);
        assert_eq!(s.shared_concepts, topics(&[("kink", &["bondage"])]));
    }

    #[test]
    fn topics_only_meet_within_the_same_category() {
        let mine = topics(&[("love", &["trust"])]);
        let theirs = topics(&[("values", &["trust"])]);
        let s = score_topics(&Weights::default(), &mine, &theirs);
        assert_eq!((s.scores.love, s.scores.values), (0.0, 0.0));
        assert!(s.shared_concepts.is_empty());
        assert_eq!(s.score, 0.0);
    }

    #[test]
    fn a_category_with_weight_zero_is_not_scored_and_not_listed() {
        let mut w = Weights::default();
        w.categories[5] = 0.0; // kink
        let with_kink = topics(&[("love", &["marriage"]), ("kink", &["bondage"])]);
        let without = topics(&[("love", &["marriage"])]);
        let s = score_topics(&w, &with_kink, &with_kink);
        assert_eq!(s.scores.kink, 0.0);
        assert!(!s.shared_concepts.contains_key("kink"));
        assert_eq!(s.score, score_topics(&w, &without, &without).score);
    }

    #[test]
    fn the_score_is_the_weighted_mean() {
        let mine = topics(&[("love", &["marriage", "trust"]), ("kink", &["bondage"])]);
        let theirs = topics(&[("love", &["marriage", "children"]), ("kink", &["bondage"])]);
        let me = Side {
            topics: &mine,
            geo: sg_home(),
        };
        let other = Side {
            topics: &theirs,
            geo: sg_home(),
        };
        let s = score(&Weights::default(), &me, &other);
        assert_eq!(
            (s.scores.love, s.scores.kink, s.scores.geo),
            (0.5, 1.0, 1.0)
        );
        // (0.3 * 0.5 + 0.3 * 1.0 + 0.2 * 1.0) / 1.25
        assert!((s.score - 0.52).abs() < 1e-9, "{}", s.score);
        assert_eq!(s.geo_match, Some(GeoMatch::City));
    }

    #[test]
    fn with_no_topics_the_score_is_the_geo_share() {
        let w = Weights::default(); // geo levels 1.0 / 0.6 / 0.3
        let none = Topics::new();
        let me = Side {
            topics: &none,
            geo: sg_home(),
        };
        let cases = [
            ("city", sg_home(), 1.0, Some(GeoMatch::City)),
            (
                "region only",
                Geo {
                    country: Some("SG"),
                    region: Some("Central"),
                    city: Some("Jurong"),
                },
                0.6,
                Some(GeoMatch::Region),
            ),
            (
                "country only",
                Geo {
                    country: Some("SG"),
                    region: Some("East"),
                    city: Some("Changi"),
                },
                0.3,
                Some(GeoMatch::Country),
            ),
            (
                "no country match",
                Geo {
                    country: Some("MY"),
                    region: Some("Central"),
                    city: Some("Singapore"),
                },
                0.0,
                None,
            ),
        ];
        for (name, geo, level, gm) in cases {
            let other = Side { topics: &none, geo };
            let s = score(&w, &me, &other);
            assert_eq!(s.scores.geo, level, "{name}");
            assert_eq!(s.geo_match, gm, "{name}");
            assert!(s.shared_concepts.is_empty(), "{name}");
            // 0.2 * level / 1.25
            assert!((s.score - 0.16 * level).abs() < 1e-9, "{name}: {}", s.score);
        }
    }

    #[test]
    fn with_every_category_off_the_score_is_geo_alone() {
        let geo_only = Weights {
            categories: [0.0; 7],
            ..Weights::default()
        };
        let mine = topics(&[("love", &["marriage"]), ("kink", &["bondage"])]);
        let me = Side {
            topics: &mine,
            geo: sg_home(),
        };
        let s = score(&geo_only, &me, &me);
        assert_eq!(s.score, 1.0, "a city match is the whole score");
        assert!(s.shared_concepts.is_empty());
        assert_eq!((s.scores.love, s.scores.kink), (0.0, 0.0));
    }

    #[test]
    fn the_score_stays_within_zero_and_one() {
        let all: Topics = crate::config::CATEGORIES
            .iter()
            .map(|category| (category.to_string(), v(&["x"])))
            .collect();
        let me = Side {
            topics: &all,
            geo: sg_home(),
        };
        let s = score(&Weights::default(), &me, &me);
        assert!((s.score - 1.0).abs() < 1e-9, "{}", s.score);
        assert_eq!(s.shared_concepts.len(), 7);

        // Weights that do not sum to one are normalised by their total.
        let heavy = Weights {
            categories: [2.0; 7],
            geo: 4.0,
            geo_levels: Weights::default().geo_levels,
        };
        assert!((score(&heavy, &me, &me).score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn scores_always_carry_all_seven_categories_and_geo() {
        let none = Topics::new();
        let json = serde_json::to_value(score_topics(&Weights::default(), &none, &none)).unwrap();
        let keys: Vec<&str> = json["scores"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "friendship",
                "geo",
                "kink",
                "life",
                "love",
                "taste",
                "values",
                "world"
            ]
        );
        assert_eq!(json["shared_concepts"], serde_json::json!({}));
    }

    #[test]
    fn overlap_denominator_uses_deduped_size() {
        let (oc, shared) = overlap(&v(&["Jazz", "jazz"]), &v(&["jazz", "tea"]));
        assert_eq!(oc, 1.0, "deduped a has size 1; raw length would give 0.5");
        assert_eq!(shared, v(&["jazz"]));
    }

    #[test]
    fn overlap_trims_and_drops_blank_entries() {
        assert_eq!(overlap(&v(&[" jazz "]), &v(&["jazz"])), (1.0, v(&["jazz"])));
        assert_eq!(
            overlap(&v(&["", "  "]), &v(&["", "jazz"])),
            (0.0, Vec::new()),
            "blank entries are never shared"
        );
    }

    #[test]
    fn serde_output_uses_lowercase_geo_match_and_null_when_no_country() {
        assert_eq!(serde_json::to_value(GeoMatch::City).unwrap(), "city");
        assert_eq!(serde_json::to_value(GeoMatch::Region).unwrap(), "region");
        assert_eq!(serde_json::to_value(GeoMatch::Country).unwrap(), "country");

        let w = Weights::default();
        let none = Topics::new();
        let me = Side {
            topics: &none,
            geo: sg_home(),
        };
        let other = Side {
            topics: &none,
            geo: Geo {
                country: Some("MY"),
                region: Some("Central"),
                city: Some("Singapore"),
            },
        };
        let json = serde_json::to_value(score(&w, &me, &other)).unwrap();
        assert!(json["geo_match"].is_null(), "{json}");
    }
}
