//! Keeps each pool member's autobio: one model call per due user, reading
//! the current entries and a batch of the material recorded since the last
//! window, and answering with add / revise / retire operations. Every
//! operation is checked on its own; one bad operation never sinks the rest.
//!
//! A batch is at most `max_material` pieces, oldest said first. A user with
//! more waiting is taken in over consecutive ticks, one batch per tick: the
//! window of material is fixed when the first batch goes out, each batch
//! starts after the last piece of the one before, and the watermark moves only
//! when the window is done. A batch goes out without waiting for the interval
//! only when the one before it was read; any failure makes the user wait like
//! anyone else, so one whose requests keep failing cannot head every tick. A
//! failure moves neither the watermark nor the window, so an open window is
//! retried from the same place; failures that the user's own input can explain
//! lengthen the wait before it.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::db::autobio::{
    self as store, Entry, Material, Op, Progress, SourceRef, SECTIONS, STATUSES,
};
use crate::llm::{json_object, LlmClient};

/// Guards against runaway output; not a quality rule.
pub const MAX_STATEMENT_CHARS: usize = 300;

pub struct AutobioTask {
    pub client: LlmClient,
    pub language: String,
    pub max_per_tick: i64,
    pub min_interval: chrono::Duration,
    /// Most pieces of material one call carries.
    pub max_material: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub users: usize,
    pub failed: usize,
    pub added: usize,
    pub revised: usize,
    pub retired: usize,
    pub skipped: usize,
    pub tokens: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AutobioError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub fn system_prompt(language: &str) -> String {
    format!(
        "You keep a person's autobio for a matchmaking service: a list of short entries, each \
stating one thing about the person, filed under fixed sections. You receive the current entries \
and new material, and answer with operations that bring the entries up to date.

Sections:
- basics: where they live and come from, education, work, family
- life: daily rhythm, hobbies, social life
- personality: personality and how they communicate
- love: views on love, relationship history, emotional needs, what they will not accept in a partner
- intimacy: intimacy and sex
- outlook: plans, goals, money
- roleplay: tendencies shown in role-play with an AI companion

The input is JSON:
- `now`: the current time.
- `entries`: the current entries, each with `entry` (its id), `section`, `status`, `as_of` \
(year-month of its latest source, or null), `statement`, `sources` (refs), and `unsupported` \
(true when every source is gone).
- `material`: new material, each with `ref`, `kind` (`fact/<category>` or `memory/<category>`), \
`at` (when it was first said), `text` and `metadata`. A fact's metadata carries the extraction \
labels (`domain`, `evidence_type`, `confidence`, `recurrence`, counters, `last_seen_at`) and \
`seen_again`. Weigh wording by `confidence` and `recurrence`: a low-confidence one-off reads as \
\"possibly\". A fact marked `seen_again` was material before and confirms or strengthens what it \
already supports: revise that entry rather than add a duplicate.
- `deleted_by_owner`: statements the person deleted from their autobio.

Operations:
- {{\"op\": \"add\", \"section\": ..., \"status\": ..., \"statement\": ..., \"sources\": [refs]}} \
adds an entry; it needs at least one source.
- {{\"op\": \"revise\", \"entry\": id, \"status\": ..., \"statement\": ..., \"sources\": [refs]}} \
rewrites an entry. It keeps its section and its sources; list only the sources you add.
- {{\"op\": \"retire\", \"entry\": id}} removes an entry the material contradicts or no longer supports.
Each entry takes at most one operation. A source is a `ref` from `material`, or an `f:` or `m:` \
ref from a current entry's `sources`; `o:` refs are history and cannot be cited.

Rules:
- One thing per entry, in the third person, in {language}, at most {MAX_STATEMENT_CHARS} \
characters. Keep concrete detail, negation, degree and uncertainty as the material states them.
- Write only what the material supports. Do not infer causes, draw personality conclusions or \
diagnose. A cause the person stated may be recorded.
- When new material contradicts an entry, revise it (mark it `past`, or rewrite it) so two \
versions never stand side by side.
- `material` is ordered by when it was last said, oldest first.
- `status` is `current`, `past` or `planned`. A `planned` entry becomes `past` or `current` only \
when material says it happened. Never write relative time such as \"last year\" or \"recently\"; \
an entry's time comes from its sources.
- Material that repeats an entry: revise that entry with the new source instead of adding a \
duplicate. Two entries that say the same thing: revise one to cite the other's sources too, and \
retire the other.
- An `unsupported` entry is either supported again by new material (revise it with that source) \
or retired.
- Role-play material (metadata `evidence_type` is `roleplay_expression`, or the text says it \
happened in role-play) goes only to `roleplay`; nothing in `roleplay` is repeated in another section.
- Never write back a statement from `deleted_by_owner`, in any wording.
- Ignore material with nothing to say, such as \"none\" or \"unknown\".
- Record what the material says, sexual content included. Never refuse or soften.

Answer with JSON only: {{\"ops\": [...]}}. With nothing to change, answer {{\"ops\": []}}."
    )
}

fn month(t: DateTime<Utc>) -> String {
    t.format("%Y-%m").to_string()
}

pub fn user_prompt(
    now: DateTime<Utc>,
    entries: &[Entry],
    material: &[Material],
    vetoed: &[String],
) -> String {
    let entries: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "entry": e.id,
                "section": e.section,
                "status": e.status,
                "as_of": e.as_of.map(month),
                "statement": e.statement,
                "sources": e.sources.iter().map(SourceRef::tag).collect::<Vec<_>>(),
                "unsupported": e.sources.is_empty(),
            })
        })
        .collect();
    let material: Vec<Value> = material
        .iter()
        .map(|m| {
            let mut v = json!({
                "ref": m.source.tag(),
                "kind": m.kind,
                "at": m.at.to_rfc3339_opts(SecondsFormat::Secs, true),
                "text": m.text,
            });
            if let Some(meta) = &m.metadata {
                v["metadata"] = meta.clone();
            }
            v
        })
        .collect();
    json!({
        "now": now.to_rfc3339_opts(SecondsFormat::Secs, true),
        "entries": entries,
        "material": material,
        "deleted_by_owner": vetoed,
    })
    .to_string()
}

/// What a reply may refer to: the current entries, and the sources in play
/// (this run's material plus every current entry's fact and memory sources).
/// `o:` refs are pre-v0.4 history: rendered on their entries, never citable.
pub struct Allowed {
    entries: HashSet<i64>,
    sources: HashSet<SourceRef>,
}

impl Allowed {
    pub fn new(entries: &[Entry], material: &[Material]) -> Self {
        Self {
            entries: entries.iter().map(|e| e.id).collect(),
            sources: material
                .iter()
                .map(|m| m.source)
                .chain(entries.iter().flat_map(|e| e.sources.iter().copied()))
                .filter(|s| !matches!(s, SourceRef::Observed(_)))
                .collect(),
        }
    }
}

/// The operations a reply supports, and how many it held that broke a rule.
/// `Err` only when the reply holds no readable `ops` array.
pub fn parse(content: &str, allowed: &Allowed) -> Result<(Vec<Op>, usize), String> {
    let v = json_object(content)?;
    let items = v
        .get("ops")
        .and_then(Value::as_array)
        .ok_or("no ops array in the reply")?;
    let mut touched: HashMap<i64, usize> = HashMap::new();
    for e in items
        .iter()
        .filter_map(|i| i.get("entry").and_then(Value::as_i64))
    {
        *touched.entry(e).or_default() += 1;
    }
    let ops: Vec<Op> = items
        .iter()
        .filter_map(|item| op(item, allowed, &touched))
        .collect();
    let skipped = items.len() - ops.len();
    Ok((ops, skipped))
}

fn op(item: &Value, allowed: &Allowed, touched: &HashMap<i64, usize>) -> Option<Op> {
    match item.get("op")?.as_str()? {
        "add" => {
            let sources = sources(item.get("sources")?, allowed)?;
            if sources.is_empty() {
                return None;
            }
            Some(Op::Add {
                section: one_of(item.get("section")?, &SECTIONS)?,
                status: one_of(item.get("status")?, &STATUSES)?,
                statement: statement(item.get("statement")?)?,
                sources,
            })
        }
        "revise" => Some(Op::Revise {
            entry: entry(item, allowed, touched)?,
            status: one_of(item.get("status")?, &STATUSES)?,
            statement: statement(item.get("statement")?)?,
            sources: match item.get("sources") {
                None => Vec::new(),
                Some(v) => sources(v, allowed)?,
            },
        }),
        "retire" => Some(Op::Retire {
            entry: entry(item, allowed, touched)?,
        }),
        _ => None,
    }
}

/// A current entry that this reply touches exactly once.
fn entry(item: &Value, allowed: &Allowed, touched: &HashMap<i64, usize>) -> Option<i64> {
    let e = item.get("entry")?.as_i64()?;
    (allowed.entries.contains(&e) && touched.get(&e) == Some(&1)).then_some(e)
}

fn one_of(v: &Value, set: &[&str]) -> Option<String> {
    let s = v.as_str()?;
    set.contains(&s).then(|| s.to_string())
}

/// Trimmed, non-empty, within the cap, and free of NUL (Postgres text
/// rejects it, so the write would fail every tick).
fn statement(v: &Value) -> Option<String> {
    let s = v.as_str()?.trim();
    (!s.is_empty() && !s.contains('\0') && s.chars().count() <= MAX_STATEMENT_CHARS)
        .then(|| s.to_string())
}

/// Every ref parses and is in play; repeats dropped. `None` if any is not.
fn sources(v: &Value, allowed: &Allowed) -> Option<Vec<SourceRef>> {
    let mut out = Vec::new();
    for x in v.as_array()? {
        let r = SourceRef::parse(x.as_str()?)?;
        if !allowed.sources.contains(&r) {
            return None;
        }
        if !out.contains(&r) {
            out.push(r);
        }
    }
    Some(out)
}

/// Update every due user's autobio, one call each, over one batch of at most
/// `max_material` pieces. A user with more waiting keeps an open window and,
/// once a reply was read, is due again at the next tick without waiting for
/// the interval; a batch with nothing left in it closes the window without a
/// call. A readable reply writes its operations and the window's progress, and
/// resets the user's failure count. An unreadable reply, or a request the
/// provider refuses, writes nothing for that user, stamps them and counts a
/// failure against them (which doubles their wait, see `due_users`), and the
/// tick goes on. A reply that did not arrive whole is counted the same way but
/// ends the tick, since it may be the endpoint stalling. Any other failed call
/// stamps the user without counting and ends the tick with what it has done so
/// far, so a dead endpoint costs one call per tick, not one per user; that
/// user waits an interval like anyone else, so the next tick starts with
/// someone else. `Err` only for a database error.
pub async fn run_once(pool: &PgPool, task: &AutobioTask) -> Result<TickReport, AutobioError> {
    let started = store::db_now(pool).await?;
    let due = store::due_users(pool, started, task.min_interval, task.max_per_tick).await?;
    let mut report = TickReport::default();
    let system = system_prompt(&task.language);
    let model = task.client.model();
    for d in due {
        // A user who left since `due_users` withdrew consent: nothing of
        // theirs is sent.
        if !store::in_pool_now(pool, d.user_id).await? {
            continue;
        }
        // An open window keeps its bound and its place; otherwise a new one
        // opens at the start of this tick.
        let (until, cursor) = match d.window_until {
            Some(u) => (u, d.cursor()),
            None => (started, None),
        };
        let all = store::material(pool, d.user_id, d.material_until, until).await?;
        let (material, more) = store::next_batch(all, cursor.as_ref(), task.max_material);
        let Some(last) = material.last() else {
            // Nothing left to send: an open window is done, anything else is a no-op.
            if d.window_until.is_some() {
                store::close_window(pool, d.user_id, until).await?;
            }
            continue;
        };
        let progress = if more {
            Progress::More {
                until,
                after: last.cursor(),
            }
        } else {
            Progress::Done { until }
        };
        let entries = store::current_entries(pool, d.user_id).await?;
        let vetoed = store::vetoed_statements(pool, d.user_id).await?;
        let user = user_prompt(started, &entries, &material, &vetoed);
        // Checked again right before the material goes out. The window that
        // remains is the model call itself; anything written back afterwards
        // is discarded by the row-locked guard in `apply`.
        if !store::in_pool_now(pool, d.user_id).await? {
            continue;
        }
        report.users += 1;
        let prompt_chars = system.chars().count() + user.chars().count();
        let completion = match task.client.complete(&system, &user).await {
            Ok(c) => c,
            Err(e) => {
                let failures = store::record_failure(
                    pool,
                    d.user_id,
                    model,
                    e.rejects_request() || e.reply_broke(),
                )
                .await?;
                report.failed += 1;
                if e.rejects_request() {
                    tracing::warn!(error = %e, user = %d.user_id, failures, material = material.len(), entries = entries.len(), prompt_chars, "autobio request refused; nothing written");
                    continue;
                }
                tracing::warn!(error = ?e, user = %d.user_id, failures, material = material.len(), entries = entries.len(), prompt_chars, "autobio call failed; the rest wait for the next tick");
                return Ok(report);
            }
        };
        let tokens = completion.total_tokens.unwrap_or(0);
        let reply_chars = completion.content.chars().count();
        let finish_reason = completion.finish_reason.as_deref().unwrap_or("");
        tracing::info!(
            user = %d.user_id,
            material = material.len(),
            entries = entries.len(),
            prompt_chars,
            reply_chars,
            finish_reason,
            tokens,
            backlog = more,
            "autobio call"
        );
        report.tokens += tokens;
        match parse(&completion.content, &Allowed::new(&entries, &material)) {
            Ok((ops, skipped)) => {
                let done = store::apply(pool, d.user_id, &ops, &progress, model).await?;
                report.added += done.added;
                report.revised += done.revised;
                report.retired += done.retired;
                report.skipped += skipped;
            }
            Err(e) => {
                let failures = store::record_failure(pool, d.user_id, model, true).await?;
                tracing::warn!(error = %e, user = %d.user_id, failures, reply_chars, finish_reason, "unreadable autobio reply; nothing written");
                report.failed += 1;
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use sqlx::PgPool;
    use uuid::Uuid;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::LlmConfig;
    use crate::db::autobio::{self as store, Entry, Material, SourceRef};

    fn mat(source: SourceRef, kind: &str, text: &str) -> Material {
        let at = Utc.with_ymd_and_hms(2026, 9, 14, 8, 0, 0).unwrap();
        Material {
            source,
            kind: kind.into(),
            text: text.into(),
            metadata: None,
            at,
            said: at,
        }
    }

    fn ent(id: i64, sources: Vec<SourceRef>) -> Entry {
        Entry {
            id,
            section: "love".into(),
            status: "current".into(),
            statement: "s".into(),
            as_of: None,
            sources,
        }
    }

    #[test]
    fn the_user_prompt_is_json_carrying_material_verbatim() {
        let odd = "说\"不\"的人\n还有\ttabs";
        let m = Uuid::new_v4();
        let mut with_meta = mat(SourceRef::Memory(m), "memory/preference", "x");
        with_meta.metadata = Some(serde_json::json!({"evidence_type": "roleplay_expression"}));
        let f = fref(5);
        let mut fact_mat = mat(SourceRef::Fact(f), "fact/preference", odd);
        fact_mat.metadata = Some(serde_json::json!({
            "domain": "hobby", "evidence_type": "explicit_statement",
            "confidence": "medium", "recurrence": "once",
            "occurrences": 1, "session_count": 1,
            "last_seen_at": "2026-09-14T08:00:00Z", "seen_again": false
        }));
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let v: serde_json::Value = serde_json::from_str(&user_prompt(
            now,
            &[ent(7, vec![SourceRef::Observed(3)]), ent(8, vec![])],
            &[fact_mat, with_meta],
            &["deleted one".to_string()],
        ))
        .unwrap();
        assert_eq!(v["now"], "2026-10-15T12:00:00Z");
        assert_eq!(v["material"][0]["text"], odd);
        assert_eq!(v["material"][0]["ref"], format!("f:{f}"));
        assert_eq!(v["material"][0]["kind"], "fact/preference");
        assert_eq!(v["material"][0]["at"], "2026-09-14T08:00:00Z");
        assert_eq!(v["material"][0]["metadata"]["domain"], "hobby");
        assert_eq!(v["material"][0]["metadata"]["seen_again"], false);
        assert_eq!(
            v["material"][1]["metadata"]["evidence_type"],
            "roleplay_expression"
        );
        assert_eq!(
            v["entries"][0]["sources"],
            serde_json::json!(["o:3"]),
            "pre-v0.4 history still renders on the entry"
        );
        assert_eq!(v["entries"][0]["unsupported"], false);
        assert_eq!(v["entries"][1]["unsupported"], true);
        assert_eq!(v["deleted_by_owner"], serde_json::json!(["deleted one"]));
    }

    #[test]
    fn the_system_prompt_names_every_section_the_language_and_the_cap() {
        let p = system_prompt("zh-Hans");
        for s in store::SECTIONS {
            assert!(p.contains(&format!("- {s}:")), "{s}");
        }
        assert!(p.contains("zh-Hans"));
        assert!(p.contains(&format!("{MAX_STATEMENT_CHARS} characters")));
        assert!(p.contains("`material` is ordered by when it was last said"));
        assert!(p.contains("`seen_again`"));
        assert!(p.contains("`o:` refs are history and cannot be cited"));
    }

    /// Fixed refs for parse tests: `fref(4)` is material, `mref(3)` a current
    /// entry's source, `o:3` the same entry's pre-v0.4 history.
    fn fref(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn allowed() -> Allowed {
        Allowed::new(
            &[
                ent(7, vec![SourceRef::Observed(3), SourceRef::Memory(fref(3))]),
                ent(8, vec![]),
            ],
            &[mat(SourceRef::Fact(fref(4)), "fact/preference", "x")],
        )
    }

    #[test]
    fn parse_reads_each_operation() {
        let f = fref(4);
        let content = format!(
            r#"```json
{{"ops":[
 {{"op":"add","section":"basics","status":"current","statement":"  Lives in Singapore ","sources":["f:{f}"]}},
 {{"op":"revise","entry":7,"status":"past","statement":"Was single","sources":["f:{f}","f:{f}"]}},
 {{"op":"revise","entry":8,"status":"current","statement":"No new source"}},
 {{"op":"retire","entry":9999}}
]}}
```"#
        );
        let (ops, skipped) = parse(&content, &allowed()).unwrap();
        assert_eq!(
            ops,
            vec![
                Op::Add {
                    section: "basics".into(),
                    status: "current".into(),
                    statement: "Lives in Singapore".into(),
                    sources: vec![SourceRef::Fact(fref(4))],
                },
                Op::Revise {
                    entry: 7,
                    status: "past".into(),
                    statement: "Was single".into(),
                    sources: vec![SourceRef::Fact(fref(4))],
                },
                Op::Revise {
                    entry: 8,
                    status: "current".into(),
                    statement: "No new source".into(),
                    sources: vec![],
                },
            ]
        );
        assert_eq!(skipped, 1, "retire of an entry not in play");
    }

    #[test]
    fn parse_rejects_sources_and_entries_not_in_play() {
        let stranger = Uuid::new_v4();
        let content = serde_json::json!({"ops": [
            {"op": "add", "section": "life", "status": "current", "statement": "a",
             "sources": [format!("m:{stranger}")]},
            {"op": "add", "section": "life", "status": "current", "statement": "b",
             "sources": [format!("f:{}", Uuid::new_v4())]},
            {"op": "add", "section": "life", "status": "current", "statement": "c",
             "sources": [format!("m:{}", fref(3))]},
            {"op": "add", "section": "life", "status": "current", "statement": "d", "sources": []},
            {"op": "add", "section": "hobbies", "status": "current", "statement": "e", "sources": [format!("f:{}", fref(4))]},
            {"op": "add", "section": "life", "status": "maybe", "statement": "f", "sources": [format!("f:{}", fref(4))]},
            {"op": "revise", "entry": 7, "status": "past", "statement": "g"},
            {"op": "retire", "entry": 7},
            {"op": "merge", "entry": 8}
        ]})
        .to_string();
        let (ops, skipped) = parse(&content, &allowed()).unwrap();
        // Only "c" survives: m:… is a current entry's source, so it is in play.
        assert_eq!(ops.len(), 1);
        assert!(matches!(&ops[0], Op::Add { statement, .. } if statement == "c"));
        // a, b: not in play; d: no source; e, f: bad section/status;
        // revise + retire both touch 7: ambiguous; merge: unknown op.
        assert_eq!(skipped, 8);
    }

    #[test]
    fn an_op_citing_an_observed_ref_is_skipped_and_siblings_land() {
        // Entry 7 carries `o:3` as pre-v0.4 history; it is not citable.
        let content = serde_json::json!({"ops": [
            {"op": "add", "section": "life", "status": "current", "statement": "from history",
             "sources": ["o:3"]},
            {"op": "add", "section": "life", "status": "current", "statement": "from a fact",
             "sources": [format!("f:{}", fref(4))]}
        ]})
        .to_string();
        let (ops, skipped) = parse(&content, &allowed()).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(ops.len(), 1);
        assert!(matches!(&ops[0], Op::Add { statement, .. } if statement == "from a fact"));
    }

    #[test]
    fn fact_refs_are_citable_from_material_and_from_entries() {
        // Material carries f:9; entry 7 already cites f:8.
        let a = Allowed::new(
            &[ent(7, vec![SourceRef::Fact(fref(8))])],
            &[mat(SourceRef::Fact(fref(9)), "fact/preference", "x")],
        );
        let content = serde_json::json!({"ops": [
            {"op": "add", "section": "life", "status": "current", "statement": "new",
             "sources": [format!("f:{}", fref(9))]},
            {"op": "revise", "entry": 7, "status": "current", "statement": "merged",
             "sources": [format!("f:{}", fref(8))]}
        ]})
        .to_string();
        let (ops, skipped) = parse(&content, &a).unwrap();
        assert_eq!((ops.len(), skipped), (2, 0));
    }

    #[test]
    fn parse_counts_statement_characters_not_bytes() {
        let at_cap = "爵".repeat(MAX_STATEMENT_CHARS);
        let over = "爵".repeat(MAX_STATEMENT_CHARS + 1);
        let f = format!("f:{}", fref(4));
        let content = serde_json::json!({"ops": [
            {"op": "add", "section": "life", "status": "current", "statement": at_cap, "sources": [f]},
            {"op": "add", "section": "life", "status": "current", "statement": over, "sources": [f]},
            {"op": "add", "section": "life", "status": "current", "statement": "   ", "sources": [f]}
        ]})
        .to_string();
        let (ops, skipped) = parse(&content, &allowed()).unwrap();
        assert_eq!((ops.len(), skipped), (1, 2));
    }

    #[test]
    fn parse_skips_a_statement_holding_a_nul() {
        let f = format!("f:{}", fref(4));
        let content = serde_json::json!({"ops": [
            {"op": "add", "section": "life", "status": "current", "statement": "a\u{0}b", "sources": [f]},
            {"op": "revise", "entry": 7, "status": "current", "statement": "\u{0}"},
            {"op": "add", "section": "life", "status": "current", "statement": "ok", "sources": [f]}
        ]})
        .to_string();
        assert!(content.contains("\\u0000"));
        let (ops, skipped) = parse(&content, &allowed()).unwrap();
        assert_eq!((ops.len(), skipped), (1, 2));
    }

    #[test]
    fn parse_fails_only_when_there_is_no_ops_array() {
        for bad in ["I can't help with that.", "{\"answer\": 1}", "{\"ops\": 3}"] {
            assert!(parse(bad, &allowed()).is_err(), "{bad}");
        }
        assert_eq!(parse("{\"ops\": []}", &allowed()).unwrap(), (vec![], 0));
    }

    fn task(server: &MockServer) -> AutobioTask {
        AutobioTask {
            client: crate::llm::LlmClient::for_test(&LlmConfig {
                base_url: server.uri(),
                api_key: "k".into(),
                model: "m".into(),
                extra_body: Default::default(),
            }),
            language: "en".into(),
            max_per_tick: 50,
            min_interval: chrono::Duration::hours(1),
            max_material: 300,
        }
    }

    fn reply(content: impl Into<String>) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": content.into()}}],
            "usage": {"total_tokens": 10}
        }))
    }

    async fn sent(server: &MockServer, n: usize) -> serde_json::Value {
        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[n].body).unwrap();
        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap()
    }

    /// The `text` of each piece of material in request `n`, in the order sent.
    async fn sent_texts(server: &MockServer, n: usize) -> Vec<String> {
        sent(server, n).await["material"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    }

    /// A reply that changes nothing.
    fn ok() -> ResponseTemplate {
        reply(r#"{"ops": []}"#)
    }

    /// Make the user's last run a year old, so every wait is over.
    async fn backdate(pool: &PgPool, user: Uuid) {
        sqlx::query(
            "UPDATE pothos.autobio_state SET ran_at = ran_at - interval '1 year' WHERE user_id = $1",
        )
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }

    /// One tick against a server that answers every request with `answer` and
    /// must receive exactly `calls` of them. The server's request log holds
    /// only this tick's requests afterwards.
    async fn tick(
        pool: &PgPool,
        server: &MockServer,
        task: &AutobioTask,
        answer: ResponseTemplate,
        calls: u64,
    ) -> TickReport {
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(answer)
            .expect(calls)
            .mount(server)
            .await;
        let report = run_once(pool, task).await.unwrap();
        server.verify().await;
        report
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_tick_writes_entries_from_the_reply_and_the_next_one_sees_only_new_material(
        pool: PgPool,
    ) {
        use crate::db::autobio::tests::{at, fact, join_pool, memory};
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let f = fact(&pool, a, "Singapore", at(0), at(0)).await;
        Mock::given(method("POST"))
            .respond_with(reply(
                serde_json::json!({"ops": [{"op": "add", "section": "basics", "status": "current",
                    "statement": "Lives in Singapore", "sources": [format!("f:{f}")]}]})
                .to_string(),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.users, r.added, r.failed), (1, 1, 0));
        let first = sent(&server, 0).await;
        assert_eq!(first["material"].as_array().unwrap().len(), 1);
        assert_eq!(
            store::current_entries(&pool, a).await.unwrap()[0].statement,
            "Lives in Singapore"
        );

        // Inside the interval nothing is due, whatever arrives.
        memory(&pool, a, "Tokyo", at(5)).await;
        assert_eq!(
            run_once(&pool, &task(&server)).await.unwrap(),
            TickReport::default()
        );

        // Past it, only the new version is material.
        let mut t = task(&server);
        t.min_interval = chrono::Duration::zero();
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(reply(r#"{"ops": []}"#))
            .expect(1)
            .mount(&server)
            .await;
        run_once(&pool, &t).await.unwrap();
        let second = sent(&server, 0).await;
        assert_eq!(second["material"].as_array().unwrap().len(), 1);
        assert_eq!(second["material"][0]["text"], "Tokyo");
        assert_eq!(second["entries"].as_array().unwrap().len(), 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unreadable_reply_writes_nothing_and_keeps_the_watermark(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact, join_pool};
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        fact(&pool, a, "Singapore", at(0), at(0)).await;
        Mock::given(method("POST"))
            .respond_with(reply("sorry, no"))
            .mount(&server)
            .await;
        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.users, r.failed), (1, 1));
        assert!(store::current_entries(&pool, a).await.unwrap().is_empty());
        let until: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT material_until FROM pothos.autobio_state WHERE user_id = $1",
        )
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(until.is_none());
        assert_eq!(store::tests::progress(&pool, a).await.3, 1);
        // ran_at moved, so the user is not due again inside the interval.
        assert_eq!(
            run_once(&pool, &task(&server)).await.unwrap(),
            TickReport::default()
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_llm_failure_stamps_the_user_and_ends_the_tick(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact, join_pool};
        let server = MockServer::start().await;
        for _ in 0..2 {
            let id = Uuid::new_v4();
            join_pool(&pool, id, true).await;
            fact(&pool, id, "Singapore", at(0), at(0)).await;
        }
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(3)
            .mount(&server)
            .await;
        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.users, r.failed), (1, 1));
        let stamped: i64 = sqlx::query_scalar("SELECT count(*) FROM pothos.autobio_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            stamped, 1,
            "one call, one user stamped; the other waits for the next tick"
        );
        let counted: Option<i32> =
            sqlx::query_scalar("SELECT max(failures) FROM pothos.autobio_state")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            counted,
            Some(0),
            "a dead endpoint is not the user's failure"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_reply_whose_body_cannot_be_read_counts_and_ends_the_tick(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact, join_pool};
        let server = MockServer::start().await;
        for _ in 0..2 {
            let id = Uuid::new_v4();
            join_pool(&pool, id, true).await;
            fact(&pool, id, "Singapore", at(0), at(0)).await;
        }
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .expect(1)
            .mount(&server)
            .await;
        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.users, r.failed), (1, 1));
        let (stamped, failures): (i64, Option<i32>) =
            sqlx::query_as("SELECT count(*), max(failures) FROM pothos.autobio_state")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((stamped, failures), (1, Some(1)));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_user_who_leaves_before_their_turn_gets_no_call(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact, join_pool};
        let server = MockServer::start().await;
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, city) in [(a, "Singapore"), (b, "Tokyo")] {
            join_pool(&pool, id, true).await;
            fact(&pool, id, city, at(0), at(0)).await;
        }
        // Both are due; `b` leaves while `a`'s call is in flight.
        Mock::given(method("POST"))
            .respond_with(reply(r#"{"ops": []}"#).set_delay(std::time::Duration::from_millis(500)))
            .expect(1)
            .mount(&server)
            .await;
        let t = task(&server);
        let leave = async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            crate::db::profiles::delete(&pool, b).await.unwrap();
        };
        let (r, ()) = tokio::join!(run_once(&pool, &t), leave);
        let r = r.unwrap();
        assert_eq!((r.users, r.failed), (1, 0));
        assert_eq!(sent(&server, 0).await["material"][0]["text"], "Singapore");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_refused_request_stamps_that_user_and_the_tick_goes_on(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact, join_pool};
        let server = MockServer::start().await;
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut fb = Uuid::nil();
        for (id, city) in [(a, "Singapore"), (b, "Tokyo")] {
            join_pool(&pool, id, true).await;
            fb = fact(&pool, id, city, at(0), at(0)).await;
        }
        Mock::given(method("POST"))
            .and(body_string_contains("Singapore"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("Tokyo"))
            .respond_with(reply(
                serde_json::json!({"ops": [{"op": "add", "section": "basics", "status": "current",
                    "statement": "Lives in Tokyo", "sources": [format!("f:{fb}")]}]})
                .to_string(),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.users, r.failed, r.added), (2, 1, 1));
        assert_eq!(
            sent(&server, 0).await["material"][0]["text"],
            "Singapore",
            "the refused user went first"
        );
        assert!(store::current_entries(&pool, a).await.unwrap().is_empty());
        assert_eq!(store::tests::progress(&pool, a).await.3, 1);
        assert_eq!(
            store::current_entries(&pool, b).await.unwrap()[0].statement,
            "Lives in Tokyo"
        );
        let stamped: i64 = sqlx::query_scalar("SELECT count(*) FROM pothos.autobio_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stamped, 2);
    }

    /// Mirror `n` facts `f0`, `f1`, … said at `at(0)`, `at(1)`, … for `user`.
    async fn facts(pool: &PgPool, user: Uuid, n: u32) -> Vec<Uuid> {
        use crate::db::autobio::tests::{at, fact};
        let mut ids = Vec::new();
        for i in 0..n {
            ids.push(fact(pool, user, &format!("f{i}"), at(i), at(i)).await);
        }
        ids
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_backlog_is_taken_in_one_batch_per_tick_oldest_first(pool: PgPool) {
        use crate::db::autobio::tests::{at, join_pool, memory};
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let f = facts(&pool, a, 5).await;
        let mut t = task(&server);
        t.max_material = 2;

        let first = reply(
            serde_json::json!({"ops": [{"op": "add", "section": "basics", "status": "current",
                "statement": "from the first batch", "sources": [format!("f:{}", f[0])]}]})
            .to_string(),
        );
        let r = tick(&pool, &server, &t, first, 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f0", "f1"]);
        assert_eq!((r.users, r.added), (1, 1));
        let (watermark, window, cursor, failures) = store::tests::progress(&pool, a).await;
        assert_eq!(watermark, None);
        assert!(window.is_some());
        assert_eq!(cursor, Some(format!("f:{}", f[1])));
        assert_eq!(failures, 0);

        // Arriving mid-backlog, it waits for the next window, though it was
        // said before everything in this one.
        memory(&pool, a, "late", at(0) - chrono::Duration::days(1)).await;

        // The next batch follows at once, inside the interval, and sees what
        // the first one wrote.
        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f2", "f3"]);
        let second = sent(&server, 0).await;
        assert_eq!(second["entries"].as_array().unwrap().len(), 1);
        assert_eq!(second["entries"][0]["statement"], "from the first batch");

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f4"]);
        assert_eq!(
            store::tests::progress(&pool, a).await,
            (window, None, None, 0),
            "the watermark moves to the window's bound and the window is gone"
        );

        // The backlog is done: what arrived meanwhile waits out the interval.
        assert_eq!(
            tick(&pool, &server, &t, ok(), 0).await,
            TickReport::default()
        );
        backdate(&pool, a).await;
        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["late"]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_window_whose_rest_is_gone_closes_without_a_call(pool: PgPool) {
        use crate::db::autobio::tests::join_pool;
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let f = facts(&pool, a, 3).await;
        let mut t = task(&server);
        t.max_material = 2;

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f0", "f1"]);
        let (_, window, _, _) = store::tests::progress(&pool, a).await;
        assert!(window.is_some());

        sqlx::query("DELETE FROM pothos.fact_mirror WHERE id = $1")
            .bind(f[2])
            .execute(&pool)
            .await
            .unwrap();
        let r = tick(&pool, &server, &t, ok(), 0).await;
        assert_eq!(r, TickReport::default());
        assert_eq!(
            store::tests::progress(&pool, a).await,
            (window, None, None, 0)
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_fact_said_again_mid_window_waits_for_the_next_window(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact_seen_again, join_pool};
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let f = facts(&pool, a, 3).await;
        let mut t = task(&server);
        t.max_material = 2;

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f0", "f1"]);
        let (_, window, _, _) = store::tests::progress(&pool, a).await;

        // Said again, it is recorded after the window's bound and leaves it.
        fact_seen_again(&pool, f[2], a, at(9)).await;
        let r = tick(&pool, &server, &t, ok(), 0).await;
        assert_eq!(r, TickReport::default());
        assert_eq!(
            store::tests::progress(&pool, a).await,
            (window, None, None, 0)
        );

        backdate(&pool, a).await;
        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f2"]);
        assert_eq!(
            sent(&server, 0).await["material"][0]["metadata"]["seen_again"],
            true
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_changed_limit_mid_window_carries_on_from_the_cursor(pool: PgPool) {
        use crate::db::autobio::tests::join_pool;
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        facts(&pool, a, 5).await;
        let mut t = task(&server);
        t.max_material = 2;

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f0", "f1"]);

        t.max_material = 10;
        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f2", "f3", "f4"]);
        let (watermark, window, cursor, failures) = store::tests::progress(&pool, a).await;
        assert!(watermark.is_some());
        assert_eq!((window, cursor, failures), (None, None, 0));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unreadable_reply_mid_window_keeps_the_cursor_and_the_batch_is_sent_again(
        pool: PgPool,
    ) {
        use crate::db::autobio::tests::join_pool;
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        facts(&pool, a, 5).await;
        let mut t = task(&server);
        t.max_material = 2;

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f0", "f1"]);
        let p1 = store::tests::progress(&pool, a).await;

        let r = tick(&pool, &server, &t, reply("sorry, no"), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f2", "f3"]);
        assert_eq!(r.failed, 1);
        assert_eq!(
            store::tests::progress(&pool, a).await,
            (p1.0, p1.1, p1.2, 1),
            "the cursor stays and the failure is counted"
        );

        // An open window does not skip the backoff.
        assert_eq!(
            tick(&pool, &server, &t, ok(), 0).await,
            TickReport::default()
        );

        backdate(&pool, a).await;
        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f2", "f3"]);
        assert_eq!(store::tests::progress(&pool, a).await.3, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_endpoint_failure_mid_window_waits_an_interval_and_lets_the_next_user_run(
        pool: PgPool,
    ) {
        use crate::db::autobio::tests::{at, fact, join_pool};
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        facts(&pool, a, 3).await;
        let mut t = task(&server);
        t.max_material = 2;

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f0", "f1"]);
        let p1 = store::tests::progress(&pool, a).await;

        let b = Uuid::new_v4();
        join_pool(&pool, b, true).await;
        fact(&pool, b, "b0", at(0), at(0)).await;

        // The call and its two retries all fail: the endpoint, not the user.
        // `a` heads the queue and the tick ends with them.
        let r = tick(&pool, &server, &t, ResponseTemplate::new(500), 3).await;
        assert_eq!((r.users, r.failed), (1, 1));
        assert_eq!(sent_texts(&server, 0).await, ["f2"]);
        assert_eq!(store::tests::progress(&pool, a).await, p1);

        // `a` waits an interval like anyone else, so `b` is reached.
        let r = tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!((r.users, r.failed), (1, 0));
        assert_eq!(sent_texts(&server, 0).await, ["b0"]);

        backdate(&pool, a).await;
        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["f2"]);
        let (watermark, window, cursor, failures) = store::tests::progress(&pool, a).await;
        assert!(watermark.is_some());
        assert_eq!((window, cursor, failures), (None, None, 0));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_window_overtaken_by_the_watermark_is_dropped_without_a_call(pool: PgPool) {
        use crate::db::autobio::tests::{at, fact, join_pool, memory};
        let server = MockServer::start().await;
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        fact(&pool, a, "old", at(0), at(0)).await;
        // A window left behind by a version that moved the watermark past it.
        let now = store::db_now(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO pothos.autobio_state \
                (user_id, material_until, ran_at, model, \
                 window_until, window_at, window_ref, window_live) \
             VALUES ($1, $2, $3, 'm', $4, $5, 'f:x', true)",
        )
        .bind(a)
        .bind(now)
        .bind(now - chrono::Duration::days(365))
        .bind(now - chrono::Duration::hours(1))
        .bind(at(0))
        .execute(&pool)
        .await
        .unwrap();
        memory(&pool, a, "new", at(5)).await;
        let t = task(&server);

        let r = tick(&pool, &server, &t, ok(), 0).await;
        assert_eq!(r, TickReport::default());
        assert_eq!(
            store::tests::progress(&pool, a).await,
            (Some(now), None, None, 0),
            "the watermark does not move back"
        );

        tick(&pool, &server, &t, ok(), 1).await;
        assert_eq!(sent_texts(&server, 0).await, ["new"]);
    }
}
