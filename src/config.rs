//! Boot-time configuration: env vars for wiring, a TOML file (`pothos.toml`)
//! for the weights and the two languages.
//! Parsing is a pure function of a lookup closure so tests never touch the
//! process environment.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

pub const MIN_CALLER_SECRET_LEN: usize = 32;
/// One year: the ceiling of `VIEWS_REWALK_SECS`. Zero is how the re-walk is
/// turned off.
const MAX_VIEWS_REWALK_SECS: u64 = 31_536_000;

/// The categories a view is filed under, in the order used everywhere.
pub const CATEGORIES: [&str; 7] = [
    "values",
    "love",
    "life",
    "friendship",
    "world",
    "kink",
    "taste",
];

#[derive(Clone)]
pub struct EngineConfig {
    pub base_url: String,
    pub export_secret: String,
    /// Unset turns the views step off.
    pub views_secret: Option<String>,
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("base_url", &self.base_url)
            .field("export_secret", &"<redacted>")
            .field(
                "views_secret",
                &self.views_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// An OpenAI-compatible chat-completions endpoint for the model steps.
#[derive(Clone)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// `LLM_EXTRA_BODY`: provider-specific fields merged into every request;
    /// empty when unset.
    pub extra_body: serde_json::Map<String, serde_json::Value>,
}

impl LlmConfig {
    /// The same endpoint and key, with `model` in place of `LLM_MODEL` when given.
    pub fn with_model(&self, model: Option<&str>) -> Self {
        let mut c = self.clone();
        if let Some(m) = model {
            c.model = m.to_string();
        }
        c
    }
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            // Keys only: a provider may take a credential in the body.
            .field(
                "extra_body_keys",
                &self.extra_body.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub bind_addr: String,
    pub caller_secret: String,
    pub engine: Option<EngineConfig>,
    pub sweep_interval: Duration,
    pub weights_path: PathBuf,
    pub llm: Option<LlmConfig>,
    pub concept_max_per_tick: i64,
    pub judge_max_per_tick: i64,
    pub judge_top_k: usize,
    pub judge_model: Option<String>,
    /// Most memories of one domain the judge reads about a person.
    pub judge_max_memories_per_domain: i64,
    /// How often the views export is read again from the start; zero turns
    /// the re-walk off.
    pub views_rewalk: Duration,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("bind_addr", &self.bind_addr)
            .field("caller_secret", &"<redacted>")
            .field(
                "engine_base_url",
                &self.engine.as_ref().map(|e| &e.base_url),
            )
            .field("sweep_interval", &self.sweep_interval)
            .field("weights_path", &self.weights_path)
            .field("llm", &self.llm)
            .field("concept_max_per_tick", &self.concept_max_per_tick)
            .field("judge_max_per_tick", &self.judge_max_per_tick)
            .field("judge_top_k", &self.judge_top_k)
            .field("judge_model", &self.judge_model)
            .field(
                "judge_max_memories_per_domain",
                &self.judge_max_memories_per_domain,
            )
            .field("views_rewalk", &self.views_rewalk)
            .finish()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct GeoLevels {
    pub city: f64,
    pub region: f64,
    pub country: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Weights {
    /// One weight per category, in `CATEGORIES` order.
    pub categories: [f64; 7],
    pub geo: f64,
    pub geo_levels: GeoLevels,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            categories: [0.1, 0.3, 0.1, 0.05, 0.1, 0.3, 0.1],
            geo: 0.2,
            geo_levels: GeoLevels {
                city: 1.0,
                region: 0.6,
                country: 0.3,
            },
        }
    }
}

fn truthy(v: Option<String>) -> bool {
    matches!(
        v.as_deref().map(str::trim),
        Some("1") | Some("true") | Some("yes")
    )
}

/// A positive integer from `value`, or `default` when unset.
fn positive(value: Option<String>, name: &str, default: i64) -> Result<i64, String> {
    match value {
        None => Ok(default),
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => Err(format!("{name} must be a positive integer: {s}")),
        },
    }
}

/// A non-negative integer from `value`, or `default` when unset.
fn non_negative(value: Option<String>, name: &str, default: i64) -> Result<i64, String> {
    match value {
        None => Ok(default),
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 0 => Ok(n),
            _ => Err(format!("{name} must be a non-negative integer: {s}")),
        },
    }
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::parse(|k| std::env::var(k).ok())
    }

    pub fn parse(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let nonblank = |k: &str| {
            get(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        let database_url = nonblank("DATABASE_URL").ok_or("DATABASE_URL is required")?;
        let caller_secret =
            nonblank("POTHOS_CALLER_SECRET").ok_or("POTHOS_CALLER_SECRET is required")?;
        if caller_secret.len() < MIN_CALLER_SECRET_LEN {
            return Err(format!(
                "POTHOS_CALLER_SECRET must be at least {MIN_CALLER_SECRET_LEN} bytes"
            ));
        }

        let engine = match (
            nonblank("ENGINE_BASE_URL"),
            nonblank("ENGINE_EXPORT_SECRET"),
        ) {
            (None, None) => None,
            (Some(base_url), Some(export_secret)) => Some(EngineConfig {
                base_url: base_url.trim_end_matches('/').to_string(),
                export_secret,
                views_secret: nonblank("ENGINE_VIEWS_SECRET"),
            }),
            (Some(_), None) => {
                return Err("ENGINE_BASE_URL is set but ENGINE_EXPORT_SECRET is not".into())
            }
            (None, Some(_)) => {
                return Err("ENGINE_EXPORT_SECRET is set but ENGINE_BASE_URL is not".into())
            }
        };
        if engine.is_none() && nonblank("ENGINE_VIEWS_SECRET").is_some() {
            return Err(
                "ENGINE_VIEWS_SECRET is set but ENGINE_BASE_URL and ENGINE_EXPORT_SECRET are not"
                    .into(),
            );
        }

        let sweep_interval = if truthy(get("SWEEP_DISABLED")) {
            Duration::ZERO
        } else {
            let secs: u64 = match nonblank("SWEEP_INTERVAL_SECS") {
                None => 300,
                Some(s) => s
                    .parse()
                    .map_err(|_| format!("SWEEP_INTERVAL_SECS is not a number: {s}"))?,
            };
            Duration::from_secs(secs)
        };

        let extra_body = match nonblank("LLM_EXTRA_BODY") {
            None => None,
            Some(s) => match serde_json::from_str::<serde_json::Value>(&s) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                Ok(_) => return Err("LLM_EXTRA_BODY must be a JSON object".into()),
                Err(e) => return Err(format!("LLM_EXTRA_BODY must be a JSON object: {e}")),
            },
        };
        let llm = match (
            nonblank("LLM_BASE_URL"),
            nonblank("LLM_API_KEY"),
            nonblank("LLM_MODEL"),
        ) {
            (None, None, None) if extra_body.is_some() => {
                return Err("LLM_EXTRA_BODY needs LLM_BASE_URL, LLM_API_KEY and LLM_MODEL".into())
            }
            (None, None, None) => None,
            (Some(base_url), Some(api_key), Some(model)) => Some(LlmConfig {
                base_url: base_url.trim_end_matches('/').to_string(),
                api_key,
                model,
                extra_body: extra_body.unwrap_or_default(),
            }),
            _ => {
                return Err(
                    "LLM_BASE_URL, LLM_API_KEY and LLM_MODEL are set together or not at all".into(),
                )
            }
        };

        let concept_max_per_tick = positive(
            nonblank("CONCEPT_MAX_PER_TICK"),
            "CONCEPT_MAX_PER_TICK",
            200,
        )?;
        // Zero turns that model step off.
        let judge_max_per_tick =
            non_negative(nonblank("JUDGE_MAX_PER_TICK"), "JUDGE_MAX_PER_TICK", 100)?;
        let judge_top_k = positive(nonblank("JUDGE_TOP_K"), "JUDGE_TOP_K", 10)? as usize;
        let judge_max_memories_per_domain = positive(
            nonblank("JUDGE_MAX_MEMORIES_PER_DOMAIN"),
            "JUDGE_MAX_MEMORIES_PER_DOMAIN",
            40,
        )?;
        let views_rewalk = match nonblank("VIEWS_REWALK_SECS") {
            None => Duration::from_secs(86_400),
            Some(s) => {
                let secs: u64 = s
                    .parse()
                    .map_err(|_| format!("VIEWS_REWALK_SECS is not a number: {s}"))?;
                if secs > MAX_VIEWS_REWALK_SECS {
                    return Err(format!(
                        "VIEWS_REWALK_SECS must be at most {MAX_VIEWS_REWALK_SECS} (one year): {s}"
                    ));
                }
                Duration::from_secs(secs)
            }
        };

        Ok(Self {
            database_url,
            bind_addr: nonblank("BIND_ADDR").unwrap_or_else(|| "0.0.0.0:8090".into()),
            caller_secret,
            engine,
            sweep_interval,
            weights_path: nonblank("POTHOS_WEIGHTS")
                .map(PathBuf::from)
                .unwrap_or_else(|| "pothos.toml".into()),
            llm,
            concept_max_per_tick,
            judge_max_per_tick,
            judge_top_k,
            judge_model: nonblank("JUDGE_MODEL"),
            judge_max_memories_per_domain,
            views_rewalk,
        })
    }
}

/// What `pothos.toml` holds, checked.
#[derive(Debug)]
pub struct PothosFile {
    pub weights: Weights,
    /// `[concepts] label_language`: the language new concept labels are
    /// written in. `en` when absent.
    pub label_language: String,
    /// `[judge] language`: the language the judge's rationale is written in.
    /// `en` when absent.
    pub judge_language: String,
}

/// The file as written.
#[derive(Deserialize)]
struct FileSections {
    weights: WeightsSection,
    geo: GeoLevels,
    #[serde(default)]
    concepts: ConceptsSection,
    #[serde(default)]
    judge: JudgeSection,
}

#[derive(Deserialize)]
struct WeightsSection {
    values: f64,
    love: f64,
    life: f64,
    friendship: f64,
    world: f64,
    kink: f64,
    taste: f64,
    geo: f64,
}

#[derive(Deserialize, Default)]
struct ConceptsSection {
    label_language: Option<String>,
}

#[derive(Deserialize, Default)]
struct JudgeSection {
    language: Option<String>,
}

impl PothosFile {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read weights file {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    /// All eight weights and the three geo levels are required; a language may
    /// be absent but not blank.
    pub fn parse(toml_text: &str) -> Result<Self, String> {
        let f: FileSections = toml::from_str(toml_text).map_err(|e| format!("pothos toml: {e}"))?;
        let s = f.weights;
        let weights = Weights {
            categories: [
                s.values,
                s.love,
                s.life,
                s.friendship,
                s.world,
                s.kink,
                s.taste,
            ],
            geo: s.geo,
            geo_levels: f.geo,
        };
        weights.check()?;
        Ok(Self {
            weights,
            label_language: language("concepts.label_language", f.concepts.label_language)?,
            judge_language: language("judge.language", f.judge.language)?,
        })
    }
}

/// The trimmed language set under `name`, or `en` when absent.
fn language(name: &str, value: Option<String>) -> Result<String, String> {
    let lang = value.as_deref().unwrap_or("en").trim();
    if lang.is_empty() {
        return Err(format!("{name} must not be blank"));
    }
    Ok(lang.to_string())
}

impl Weights {
    /// Every weight is non-negative, their sum is finite and above zero, and no
    /// geo level is above 1.0.
    fn check(&self) -> Result<(), String> {
        let geo_levels = [
            ("geo.city", self.geo_levels.city),
            ("geo.region", self.geo_levels.region),
            ("geo.country", self.geo_levels.country),
        ];
        let weights = CATEGORIES
            .iter()
            .zip(self.categories)
            .map(|(category, v)| (format!("weights.{category}"), v))
            .chain([("weights.geo".to_string(), self.geo)]);
        for (name, v) in weights.chain(geo_levels.map(|(name, v)| (name.to_string(), v))) {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} must be a non-negative number, got {v}"));
            }
        }
        // A level above 1.0 pushes the score past 1.0, breaking the [0, 1] contract.
        for (name, v) in geo_levels {
            if v > 1.0 {
                return Err(format!("{name} must be at most 1.0, got {v}"));
            }
        }
        // Weights that are finite one by one can still add up to infinity.
        if !self.total().is_finite() || self.total() <= 0.0 {
            return Err("weights sum must be finite and > 0".into());
        }
        Ok(())
    }

    /// Divisor that maps the weighted sum onto [0, 1].
    pub fn total(&self) -> f64 {
        self.categories.iter().sum::<f64>() + self.geo
    }

    /// The categories with a weight above zero, in `CATEGORIES` order. A
    /// category at zero is switched off: its views are not filed under topics,
    /// not scored, and not shown to the judge.
    pub fn open_categories(&self) -> Vec<String> {
        CATEGORIES
            .iter()
            .zip(self.categories)
            .filter(|(_, weight)| *weight > 0.0)
            .map(|(category, _)| category.to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn minimal_config_defaults_bind_and_disables_sweeper() {
        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ]))
        .unwrap();
        assert_eq!(c.bind_addr, "0.0.0.0:8090");
        assert!(c.engine.is_none());
        assert_eq!(c.sweep_interval, Duration::from_secs(300));
        assert_eq!(c.weights_path, PathBuf::from("pothos.toml"));
    }

    #[test]
    fn caller_secret_is_required_and_at_least_32_bytes() {
        let err = Config::parse(env(&[("DATABASE_URL", "postgres://x")])).unwrap_err();
        assert!(err.contains("POTHOS_CALLER_SECRET"));
        let err = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", "short"),
        ]))
        .unwrap_err();
        assert!(err.contains("32"));
    }

    #[test]
    fn engine_vars_are_both_or_neither() {
        let err = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("ENGINE_BASE_URL", "http://engine:8080"),
        ]))
        .unwrap_err();
        assert!(err.contains("ENGINE_EXPORT_SECRET"));

        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("ENGINE_BASE_URL", "http://engine:8080/"),
            ("ENGINE_EXPORT_SECRET", SECRET),
        ]))
        .unwrap();
        let e = c.engine.unwrap();
        assert_eq!(e.base_url, "http://engine:8080", "trailing slash trimmed");
        assert!(e.views_secret.is_none(), "unset views secret stays unset");
    }

    #[test]
    fn views_secret_rides_the_engine_pair() {
        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("ENGINE_BASE_URL", "http://engine:8080"),
            ("ENGINE_EXPORT_SECRET", SECRET),
            ("ENGINE_VIEWS_SECRET", "v-secret"),
        ]))
        .unwrap();
        let e = c.engine.unwrap();
        assert_eq!(e.views_secret.as_deref(), Some("v-secret"));
        assert!(!format!("{e:?}").contains("v-secret"), "{e:?}");

        // Blank counts as unset.
        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("ENGINE_BASE_URL", "http://engine:8080"),
            ("ENGINE_EXPORT_SECRET", SECRET),
            ("ENGINE_VIEWS_SECRET", "   "),
        ]))
        .unwrap();
        assert!(c.engine.unwrap().views_secret.is_none());

        // Set without the engine pair refuses boot.
        let err = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("ENGINE_VIEWS_SECRET", "v-secret"),
        ]))
        .unwrap_err();
        assert!(err.contains("ENGINE_VIEWS_SECRET"), "{err}");
    }

    #[test]
    fn sweep_disabled_or_zero_interval_turns_sweeper_off() {
        for pairs in [
            vec![("SWEEP_DISABLED", "1")],
            vec![("SWEEP_INTERVAL_SECS", "0")],
        ] {
            let mut all = vec![
                ("DATABASE_URL", "postgres://x"),
                ("POTHOS_CALLER_SECRET", SECRET),
            ];
            all.extend(pairs);
            let c = Config::parse(env(&all)).unwrap();
            assert_eq!(c.sweep_interval, Duration::ZERO);
        }
    }

    const SHIPPED: &str = include_str!("../pothos.toml");

    /// The shipped file with each `key = …` line given a new value.
    fn file_with(pairs: &[(&str, &str)]) -> String {
        SHIPPED
            .lines()
            .map(|line| {
                pairs
                    .iter()
                    .find(|(key, _)| line.starts_with(&format!("{key} =")))
                    .map(|(key, value)| format!("{key} = {value}"))
                    .unwrap_or_else(|| line.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The shipped weights and geo credits followed by `rest`, in place of the
    /// two language tables.
    fn without_languages(rest: &str) -> String {
        let (weights, _) = SHIPPED.split_once("[concepts]").unwrap();
        assert!(!weights.contains("[judge]"));
        format!("{weights}{rest}")
    }

    #[test]
    fn the_shipped_pothos_toml_parses_whole() {
        let file = PothosFile::parse(SHIPPED).unwrap();
        assert_eq!(file.label_language, "en");
        assert_eq!(file.judge_language, "en");
        let w = file.weights;
        assert_eq!(w, Weights::default());
        assert_eq!(
            CATEGORIES,
            [
                "values",
                "love",
                "life",
                "friendship",
                "world",
                "kink",
                "taste"
            ]
        );
        assert_eq!(w.categories, [0.1, 0.3, 0.1, 0.05, 0.1, 0.3, 0.1]);
        assert_eq!(w.geo, 0.2);
        assert_eq!(
            (w.geo_levels.city, w.geo_levels.region, w.geo_levels.country),
            (1.0, 0.6, 0.3)
        );
    }

    #[test]
    fn a_weights_file_missing_any_of_the_eight_is_refused() {
        for key in CATEGORIES.into_iter().chain(["geo"]) {
            let kept: Vec<&str> = SHIPPED
                .lines()
                .filter(|line| !line.starts_with(&format!("{key} =")))
                .collect();
            assert_eq!(kept.len() + 1, SHIPPED.lines().count(), "{key}");
            let err = PothosFile::parse(&kept.join("\n")).unwrap_err();
            assert!(err.contains(&format!("missing field `{key}`")), "{err}");
        }
        // A file that names other weights than these eight.
        assert!(PothosFile::parse(
            "[weights]\ninterests = 0.5\npersonality_traits = 0.3\ngeo = 0.2\n\
             [geo]\ncity = 1.0\nregion = 0.6\ncountry = 0.3\n"
        )
        .is_err());
    }

    #[test]
    fn weights_must_be_non_negative_finite_and_sum_above_zero() {
        for key in ["love", "geo"] {
            for bad in ["-1", "nan", "inf"] {
                let err = PothosFile::parse(&file_with(&[(key, bad)])).unwrap_err();
                assert!(
                    err.contains(&format!("weights.{key}")),
                    "{key}={bad}: {err}"
                );
            }
        }
        let zeros: Vec<(&str, &str)> = CATEGORIES
            .into_iter()
            .chain(["geo"])
            .map(|key| (key, "0"))
            .collect();
        let err = PothosFile::parse(&file_with(&zeros)).unwrap_err();
        assert!(err.contains("sum"), "{err}");
        // Each finite, the sum not.
        let err =
            PothosFile::parse(&file_with(&[("love", "1e308"), ("kink", "1e308")])).unwrap_err();
        assert!(err.contains("sum"), "{err}");
    }

    #[test]
    fn all_categories_at_zero_with_geo_on_is_accepted() {
        let zeros: Vec<(&str, &str)> = CATEGORIES.into_iter().map(|key| (key, "0")).collect();
        let w = PothosFile::parse(&file_with(&zeros)).unwrap().weights;
        assert_eq!(w.categories, [0.0; 7]);
        assert_eq!(w.total(), 0.2);
        assert!(w.open_categories().is_empty());
    }

    #[test]
    fn open_categories_lists_only_positive_weights_in_order() {
        assert_eq!(Weights::default().open_categories(), CATEGORIES);
        let w = PothosFile::parse(&file_with(&[("love", "0"), ("taste", "0.0")]))
            .unwrap()
            .weights;
        assert_eq!(
            w.open_categories(),
            ["values", "life", "friendship", "world", "kink"]
        );
    }

    #[test]
    fn a_weight_that_changes_but_stays_above_zero_leaves_the_open_set_unchanged() {
        let w = PothosFile::parse(&file_with(&[("kink", "0.2")]))
            .unwrap()
            .weights;
        assert_ne!(w, Weights::default());
        assert_eq!(w.open_categories(), CATEGORIES);
    }

    #[test]
    fn geo_levels_above_one_are_rejected_by_name() {
        for key in ["city", "region", "country"] {
            let err = PothosFile::parse(&file_with(&[(key, "1.5")])).unwrap_err();
            assert!(err.contains(&format!("geo.{key}")), "{err}");
        }
        // Exactly 1.0 is the ceiling, not over it.
        assert!(PothosFile::parse(&file_with(&[
            ("city", "1.0"),
            ("region", "1.0"),
            ("country", "1.0")
        ]))
        .is_ok());
    }

    #[test]
    fn llm_config_debug_redacts_the_key() {
        let c = LlmConfig {
            base_url: "http://llm".into(),
            api_key: "sk-very-secret".into(),
            model: "m".into(),
            extra_body: Default::default(),
        };
        let shown = format!("{c:?}");
        assert!(!shown.contains("sk-very-secret"), "{shown}");
        assert!(
            shown.contains("http://llm") && shown.contains("\"m\""),
            "{shown}"
        );
    }
    #[test]
    fn llm_vars_are_all_or_none_and_the_base_url_loses_its_trailing_slash() {
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ];
        for partial in [
            vec![("LLM_BASE_URL", "http://llm/v1")],
            vec![("LLM_BASE_URL", "http://llm/v1"), ("LLM_API_KEY", "k")],
            vec![("LLM_MODEL", "m")],
        ] {
            let mut all = base.to_vec();
            all.extend(partial);
            let err = Config::parse(env(&all)).unwrap_err();
            assert!(
                err.contains("LLM_BASE_URL, LLM_API_KEY and LLM_MODEL"),
                "{err}"
            );
        }

        assert!(Config::parse(env(&base)).unwrap().llm.is_none());

        let mut all = base.to_vec();
        all.extend([
            ("LLM_BASE_URL", "http://llm/v1/"),
            ("LLM_API_KEY", "k"),
            ("LLM_MODEL", "m"),
        ]);
        let llm = Config::parse(env(&all)).unwrap().llm.unwrap();
        assert_eq!(llm.base_url, "http://llm/v1");
        assert_eq!((llm.api_key.as_str(), llm.model.as_str()), ("k", "m"));
    }

    #[test]
    fn llm_extra_body_is_a_json_object_beside_the_llm_vars() {
        let llm = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("LLM_BASE_URL", "http://llm/v1"),
            ("LLM_API_KEY", "k"),
            ("LLM_MODEL", "m"),
        ];
        assert!(Config::parse(env(&llm))
            .unwrap()
            .llm
            .unwrap()
            .extra_body
            .is_empty());

        let mut ok = llm.to_vec();
        ok.push((
            "LLM_EXTRA_BODY",
            r#"{"venice_parameters":{"include_venice_system_prompt":false}}"#,
        ));
        let c = Config::parse(env(&ok)).unwrap().llm.unwrap();
        assert_eq!(
            c.extra_body["venice_parameters"]["include_venice_system_prompt"],
            false
        );

        for bad in ["[]", "\"x\"", "1", "{not json"] {
            let mut all = llm.to_vec();
            all.push(("LLM_EXTRA_BODY", bad));
            let err = Config::parse(env(&all)).unwrap_err();
            assert!(err.contains("LLM_EXTRA_BODY"), "{bad}: {err}");
        }

        let alone = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("LLM_EXTRA_BODY", "{}"),
        ];
        assert!(Config::parse(env(&alone))
            .unwrap_err()
            .contains("LLM_EXTRA_BODY"));
    }

    /// The commented example in `.env.example`, uncommented and read the way
    /// `serve` reads `.env`, boots.
    #[test]
    fn the_env_example_llm_extra_body_line_boots_once_uncommented() {
        let line = include_str!("../.env.example")
            .lines()
            .find_map(|l| l.strip_prefix("# LLM_EXTRA_BODY="))
            .expect("the example line");
        let (_, value) = dotenvy::from_read_iter(format!("LLM_EXTRA_BODY={line}\n").as_bytes())
            .next()
            .unwrap()
            .unwrap();
        let all = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("LLM_BASE_URL", "http://llm/v1"),
            ("LLM_API_KEY", "k"),
            ("LLM_MODEL", "m"),
            ("LLM_EXTRA_BODY", value.as_str()),
        ];
        let c = Config::parse(env(&all)).unwrap().llm.unwrap();
        assert_eq!(
            c.extra_body["venice_parameters"]["include_venice_system_prompt"],
            false
        );
    }

    #[test]
    fn concept_max_per_tick_defaults_to_200_and_must_be_positive() {
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ];
        assert_eq!(Config::parse(env(&base)).unwrap().concept_max_per_tick, 200);
        for bad in ["0", "-3", "many"] {
            let mut all = base.to_vec();
            all.push(("CONCEPT_MAX_PER_TICK", bad));
            let err = Config::parse(env(&all)).unwrap_err();
            assert!(err.contains("CONCEPT_MAX_PER_TICK"), "{bad}: {err}");
        }
        let mut all = base.to_vec();
        all.push(("CONCEPT_MAX_PER_TICK", "50"));
        assert_eq!(Config::parse(env(&all)).unwrap().concept_max_per_tick, 50);
    }

    #[test]
    fn the_llm_key_never_shows_in_config_debug() {
        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("LLM_BASE_URL", "http://llm/v1"),
            ("LLM_API_KEY", "sk-very-secret"),
            ("LLM_MODEL", "m"),
        ]))
        .unwrap();
        assert!(!format!("{c:?}").contains("sk-very-secret"));
    }

    #[test]
    fn llm_extra_body_values_never_show_in_config_debug() {
        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("LLM_BASE_URL", "http://llm/v1"),
            ("LLM_API_KEY", "k"),
            ("LLM_MODEL", "m"),
            ("LLM_EXTRA_BODY", r#"{"provider_token":"tok-very-secret"}"#),
        ]))
        .unwrap();
        let shown = format!("{c:?}");
        assert!(!shown.contains("tok-very-secret"), "{shown}");
        assert!(
            shown.contains("provider_token"),
            "keys stay visible: {shown}"
        );
    }

    #[test]
    fn label_language_defaults_to_en_and_rejects_blank() {
        for absent in ["", "[concepts]\n"] {
            let file = PothosFile::parse(&without_languages(absent)).unwrap();
            assert_eq!(file.label_language, "en", "{absent:?}");
        }
        let set = file_with(&[("label_language", "\"zh-Hans\"")]);
        assert_eq!(PothosFile::parse(&set).unwrap().label_language, "zh-Hans");
        let blank = file_with(&[("label_language", "\"  \"")]);
        let err = PothosFile::parse(&blank).unwrap_err();
        assert!(err.contains("label_language"), "{err}");
    }

    #[test]
    fn views_rewalk_defaults_to_a_day_and_is_bounded_to_a_year() {
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ];
        assert_eq!(
            Config::parse(env(&base)).unwrap().views_rewalk,
            Duration::from_secs(86_400)
        );
        // Zero turns the re-walk off.
        for (value, secs) in [("0", 0), ("600", 600), ("31536000", 31_536_000)] {
            let mut all = base.to_vec();
            all.push(("VIEWS_REWALK_SECS", value));
            assert_eq!(
                Config::parse(env(&all)).unwrap().views_rewalk,
                Duration::from_secs(secs)
            );
        }
        for bad in ["31536001", "abc", "-1"] {
            let mut all = base.to_vec();
            all.push(("VIEWS_REWALK_SECS", bad));
            let err = Config::parse(env(&all)).unwrap_err();
            assert!(err.contains("VIEWS_REWALK_SECS"), "{bad}: {err}");
        }
    }

    #[test]
    fn judge_max_memories_per_domain_defaults_to_40_and_must_be_positive() {
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ];
        assert_eq!(
            Config::parse(env(&base))
                .unwrap()
                .judge_max_memories_per_domain,
            40
        );
        let mut all = base.to_vec();
        all.push(("JUDGE_MAX_MEMORIES_PER_DOMAIN", "5"));
        assert_eq!(
            Config::parse(env(&all))
                .unwrap()
                .judge_max_memories_per_domain,
            5
        );
        for bad in ["0", "-1", "x"] {
            let mut all = base.to_vec();
            all.push(("JUDGE_MAX_MEMORIES_PER_DOMAIN", bad));
            let err = Config::parse(env(&all)).unwrap_err();
            assert!(
                err.contains("JUDGE_MAX_MEMORIES_PER_DOMAIN"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn variables_this_service_does_not_read_are_ignored() {
        let c = Config::parse(env(&[
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
            ("ENGINE_FACTS_SECRET", "f-secret"),
            ("AUTOBIO_MAX_PER_TICK", "abc"),
            ("AUTOBIO_MIN_INTERVAL_SECS", "-1"),
            ("AUTOBIO_MAX_MATERIAL_PER_CALL", "0"),
            ("AUTOBIO_MODEL", "big-model"),
        ]))
        .unwrap();
        assert!(c.engine.is_none());
        assert!(c.judge_model.is_none());
    }

    #[test]
    fn judge_settings_default_and_validate() {
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ];
        let c = Config::parse(env(&base)).unwrap();
        assert_eq!(c.judge_max_per_tick, 100);
        assert!(c.judge_model.is_none());
        for bad in ["-1", "x"] {
            let mut all = base.to_vec();
            all.push(("JUDGE_MAX_PER_TICK", bad));
            let err = Config::parse(env(&all)).unwrap_err();
            assert!(err.contains("JUDGE_MAX_PER_TICK"), "{bad}: {err}");
        }
        // Zero turns the step off.
        let mut all = base.to_vec();
        all.push(("JUDGE_MAX_PER_TICK", "0"));
        assert_eq!(Config::parse(env(&all)).unwrap().judge_max_per_tick, 0);
        let mut all = base.to_vec();
        all.push(("JUDGE_MODEL", "judge-model"));
        assert_eq!(
            Config::parse(env(&all)).unwrap().judge_model.as_deref(),
            Some("judge-model")
        );
    }

    #[test]
    fn judge_top_k_defaults_to_10_and_must_be_positive() {
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("POTHOS_CALLER_SECRET", SECRET),
        ];
        assert_eq!(Config::parse(env(&base)).unwrap().judge_top_k, 10);
        let mut all = base.to_vec();
        all.push(("JUDGE_TOP_K", "0"));
        assert!(Config::parse(env(&all))
            .unwrap_err()
            .contains("JUDGE_TOP_K"));
    }

    #[test]
    fn with_model_overrides_only_the_model() {
        let c = LlmConfig {
            base_url: "http://llm".into(),
            api_key: "k".into(),
            model: "m".into(),
            extra_body: Default::default(),
        };
        let o = c.with_model(Some("other"));
        assert_eq!(
            (o.base_url.as_str(), o.api_key.as_str(), o.model.as_str()),
            ("http://llm", "k", "other")
        );
        assert_eq!(c.with_model(None).model, "m");
    }

    #[test]
    fn judge_language_defaults_to_en_and_refuses_blank() {
        for absent in ["", "[judge]\n"] {
            let file = PothosFile::parse(&without_languages(absent)).unwrap();
            assert_eq!(file.judge_language, "en", "{absent:?}");
        }
        let set = file_with(&[("language", "\"zh-Hans\"")]);
        assert_eq!(PothosFile::parse(&set).unwrap().judge_language, "zh-Hans");
        let blank = file_with(&[("language", "\" \"")]);
        let err = PothosFile::parse(&blank).unwrap_err();
        assert!(err.contains("judge.language"), "{err}");
    }

    #[test]
    fn a_blank_language_or_a_missing_weight_names_its_key() {
        let no_kink = SHIPPED.replace("kink = 0.3\n", "");
        assert_ne!(no_kink, SHIPPED);
        for (text, key) in [
            (file_with(&[("language", "\" \"")]), "judge.language"),
            (
                file_with(&[("label_language", "\"\"")]),
                "concepts.label_language",
            ),
            (no_kink, "kink"),
        ] {
            let err = PothosFile::parse(&text).unwrap_err();
            assert!(err.contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn an_autobio_table_in_the_file_is_ignored() {
        let text = format!("{SHIPPED}\n[autobio]\nlanguage = \"zh-Hans\"\n");
        let file = PothosFile::parse(&text).unwrap();
        assert_eq!(file.weights, Weights::default());
        assert_eq!(file.judge_language, "en");
        assert_eq!(file.label_language, "en");
    }
}
