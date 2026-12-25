# pothos-heart

An open-source matchmaking engine. It reads what an AI companion has learned about a person and ranks the real people who could meet them — with the reason attached.

- **Hard filter in SQL**: bidirectional gender, bidirectional age window. Missing data never excludes anyone, and nothing a person said to the companion does either.
- **Topics**: the companion's engine keeps *views*, one-sentence statements of where a person stands. An LLM files each usable view under up to three stance-free topics from a shared vocabulary, so "believes in marriage" and "does not believe in marriage" meet at "marriage".
- **Soft score in Rust**: overlap coefficient per category over topics (`|A∩B| / min(|A|,|B|)`), geo by level, weighted into `[0, 1]`. Every candidate comes back with the shared topics that produced the score.
- **Judge**: an LLM reads both users' views and shared memories and grades the pair; the grade reranks the candidate list. Nobody is dropped.
- **Nothing persisted about matches.** The ranking is computed on request; "seen / skipped / matched" is the product layer's state. The judge's grades are cached per pair, with the version of each user it read.

Three inputs:

| Mirror | Source | How it arrives |
|---|---|---|
| `pothos.view_mirror` | an [eros-engine](https://github.com/etherfunlab/eros-engine) deployment's `GET /svc/v1/views/changes` | pulled by the built-in sweeper |
| `pothos.memory_mirror` | the same deployment's `GET /svc/v1/memories/changes` | pulled by the built-in sweeper |
| `pothos.match_profiles` | the product layer's self-filled profile (gender, who they seek, birth date, country / region / city, age window) | pushed via `PUT /v1/profiles/{user_id}` |

A user is in the *pool* when their `match_profiles` row has `active: true`. The mirrors hold every user the engine exports; only pool members' views and memories are sent to a model.

## The sweep

The sweeper runs six steps in this order, then waits `SWEEP_INTERVAL_SECS` and starts again:

| Step | Reads | Needs |
|---|---|---|
| 1. Erased users | `GET /svc/v1/insights/deletions` | `ENGINE_EXPORT_SECRET` |
| 2. Deleted rows | `GET /svc/v1/rows/deletions` | `ENGINE_EXPORT_SECRET` |
| 3. Memories | `GET /svc/v1/memories/changes` | `ENGINE_EXPORT_SECRET` |
| 4. Views | `GET /svc/v1/views/changes` | `ENGINE_VIEWS_SECRET`; unset, nothing is requested |
| 5. Concept step | the mirrored views | `LLM_*` |
| 6. Judge | the mirrored views and memories | `LLM_*` |

A step that fails logs a warning, the later ones still run, and the next sweep tries again. There is one exception: when step 1 or 2 fails, for whatever reason, steps 5 and 6 are skipped for that sweep, because the mirrors may still hold something its owner deleted. Each page is stored together with its cursor, so a step that fails midway resumes from the last page that landed; a re-walk of the views (below) starts over instead. Each walk starts a few seconds behind the last row it stored (the engine stamps a row's time when a write starts but the row is visible only at commit); a row read again unchanged has no effect.

Run the sweeper on one instance only; set `SWEEP_DISABLED=1` on the others.

## Views and topics

A view has a category, a statement and a `level`, the engine's confidence in it: `past`, `low`, `mid`, `high`, or `null` when the engine computed none. Every view is mirrored. A view is *confident* at `mid` or `high`, and *usable* when it is confident and its category is switched on; only usable views are filed, scored and shown to the judge. An unknown level or category is mirrored and never used.

The weights `pothos.toml` ships with, one per category plus `geo`:

| `kink` | `love` | `values` | `life` | `world` | `taste` | `friendship` | `geo` |
|---|---|---|---|---|---|---|---|
| 0.3 | 0.3 | 0.1 | 0.1 | 0.1 | 0.1 | 0.05 | 0.2 |

`score` is the weighted sum of the seven overlaps and the geo credit, divided by the total of the weights. All eight weights are required, none may be negative, and their sum must be above zero and finite; anything else refuses boot.

**A category at weight 0 is off entirely**: its views are not filed under topics, not scored and not shown to the judge. Use it to keep a kind of view out of matching, such as `kink`, or `world`, which holds political and religious positions. The switch covers views only: the judge still reads the usable memories, whatever they mention.

**Turning a category off or on clears the judge's grades.** Each `serve` start compares the set of switched-on categories with the one stored at the previous start. When they differ it deletes every verdict, stores its own set and logs "the set of open categories changed; every verdict is cleared". Only which categories are on counts: moving a weight from 0.3 to 0.2 clears nothing, moving it to or from 0 does, and `geo` is not part of the set. Queued pairs stay queued; the others are judged again as candidates requests queue them.

A verdict is stored only under the set of the latest start. A judge whose own set is another one judges nothing, and queued pairs stay queued for the judge on the applied set. When a start changes the set while a judge step is still running on the old one, the verdict of a call already in flight is not written, its pair stays queued like the ones behind it, and the step ends. A step that ends for this reason, at its first pair or a later one, logs "the judge's open categories are not the applied set; no pair is judged this sweep"; while the sets differ, that is every sweep that finds a pair queued. The remedy: make every instance read the same `pothos.toml` and restart the instance that sweeps, since a start applies its own set.

So instances that share a database must share one `pothos.toml`, those with `SWEEP_DISABLED=1` included, since every `serve` start makes the comparison. Where their sets differ, each start that follows one on another set clears the verdicts again, and only a judge on the set of the instance that started last stores any.

**The daily re-walk.** The engine computes `level` as the stream is read, and a level can move without the view being sent again. So once `VIEWS_REWALK_SECS` (default 86400) has passed since the last complete one, the views step reads the whole stream from the start. A re-walk that fails midway starts over on the next sweep. A view read again unchanged keeps its topics and moves no version. `0` turns the re-walk off.

**The concept step** takes the usable views of pool members that have no decision yet, oldest first, 40 per call and at most `CONCEPT_MAX_PER_TICK` per sweep, and sends them to an OpenAI-compatible model with the whole vocabulary in the prompt. For each view the model gives zero to three topics, reusing a label or coining one; a topic says what the view is about, never which side it takes. New labels are written in `[concepts] label_language` from `pothos.toml` (default `en`).

- Each answer is checked on its own. Labels are stored trimmed and lowercase; one longer than 24 characters or holding a control character is dropped, only the first three are kept, and what is left is the decision. A view the reply leaves out or answers twice waits for the next sweep.
- A decision without topics means the view takes no part in the score. The judge still reads the view. A view with no decision yet takes no part in the score either.
- When the provider refuses a batch (a 4xx such as moderation, or a reply without content), or the reply is not the JSON asked for, the batch's views are sent again one by one. A view that is again refused, or whose own reply is not that JSON, is recorded without topics, but only when at least one view of that batch was answered. Each view recorded this way is logged: "a view got no usable answer on its own and is recorded as taking no part", with the view's id as `view` and a `reason`, which is the provider's status ("llm answered HTTP …"), "no content" or "the reply could not be read". When views were left to send and none was answered, the model is taken to be failing every request: nothing is recorded and the step ends for that sweep.
- That last case repeats: the same views head the next sweep, and the views behind their batch wait until one of the batch is answered. The log shows "concept batch refused or unreadable; sending its views one by one" and then "concept step failed; views stay undecided" on every sweep; a single view whose reply is not the JSON asked for is not sent twice, so only the second line appears. The `error` on the second line tells the two apart: "llm answered HTTP …" or "llm reply has no message content" is a refusal, "no view of the batch got a readable answer: …" a reply that is not the JSON asked for. The remedy is the same. Fix the model setting if it is wrong. To get a view out of the way before the model decides on it, record the decision by hand; it then takes no part in the score. These two lines do not name the views. This lists the undecided ones in the order the step takes them, so the stuck batch is at the top; keep only the categories whose weight is above 0:

  ```sql
  SELECT v.id, v.category, v.statement
  FROM pothos.view_mirror v
  JOIN pothos.match_profiles p ON p.user_id = v.user_id AND p.active
  WHERE v.level IN ('mid', 'high')
    AND v.category IN ('values', 'love', 'life', 'friendship', 'world', 'kink', 'taste')
    AND NOT EXISTS (SELECT 1 FROM pothos.view_decisions d WHERE d.view_id = v.id)
  ORDER BY v.recorded_at, v.id
  LIMIT 40;

  INSERT INTO pothos.view_decisions (view_id, model) VALUES ('<id>', 'manual');
  ```

- When the provider is unreachable, runs past the timeout, or turns every request away (401, 402, 408, 429, or a 5xx after two retries), the step ends for that sweep and the views left wait for the next one.
- A view whose category or statement changes is filed again; a change of level alone keeps its topics. To have a view filed again after changing the model: `DELETE FROM pothos.view_decisions WHERE view_id = …`.

## Shared memories

The judge also reads memories the engine shares across a user's characters. `metadata.domain` decides which, compared without regard to case or surrounding space:

| Stored domain | Read as |
|---|---|
| `romance` | `romance`: feelings about and hopes for love |
| `limit` | `limit`: what must not be done to them, how they want to be addressed |
| `everyday`, `lifestyle`, `hobby`, `communication`, `technology` | `everyday`: everyday likes and habits |
| `other` | `other` |
| anything else, or none | not used |

Memories filed under a person's situation or health are never used: the engine keeps them private and does not export them, and a mirrored row under any such label (`career`, `family`, `health`) falls in the last line of the table. The label alone decides; the text is not inspected. The mapping is the SQL view `pothos.usable_memories`.

## Judge

`GET /v1/match/candidates/{user_id}` queues the pairs among its top `JUDGE_TOP_K` candidates by score that lack a fresh grade, provided both users have a usable view. The sweeper's judge step takes up to `JUDGE_MAX_PER_TICK` pairs, oldest request first, and grades each `strong`, `promising`, `unclear` or `poor`. One call reads, for each of the two:

- all their usable views by category, `high` before `mid`, then the most recently updated first;
- their usable memories by domain, the newest `JUDGE_MAX_MEMORIES_PER_DOMAIN` of each (default 40).

Views that meet at a topic may agree, complete each other or clash. The score cannot tell; the judge reads the statements and can.

Candidates carry the grade as `chemistry` and are reordered by it: strong, promising, then unjudged and unclear by score, poor last. Without a model configured nothing is queued and `chemistry` is always `null`. That holds per instance: an instance that serves `/v1/match/candidates` shows `chemistry` only when `LLM_*` is set on it, even one running with `SWEEP_DISABLED=1`.

**Versions.** A user's version is the last time a usable view or usable memory of theirs was stored or changed here; a user without a usable view has none. The grade is cached with both versions.

- *Stale*: a usable view or memory stored for the first time, or a view that is usable after its statement or level changed, moves the version. The next candidates request that ranks the pair high enough queues it again, and the old grade stays on the candidate until it is judged again.
- *Deleted*: when something the judge may have read goes away, every verdict naming that user is deleted, and `chemistry` is `null` until the pair is judged again. That is the case when a confident view is deleted, stops being confident or changes category, and when a usable memory is deleted. Turning a category off or on deletes every verdict, whoever it names, at the next `serve` start; see [Views and topics](#views-and-topics).
- *Neither*: cached grades stay as they are, still fresh, after a change of the judge's model (`JUDGE_MODEL`, or `LLM_MODEL` while `JUDGE_MODEL` is unset), `[judge] language` or `JUDGE_MAX_MEMORIES_PER_DOMAIN`. To have pairs judged again under the new setting, run `DELETE FROM pothos.pair_verdicts`.

**Failures.** A request the provider refuses, or a reply without a valid grade and rationale, drops that pair until a later candidates request queues it again, and the step moves on. When the provider is unreachable or turns every request away, the step ends for that sweep; the pairs stay queued, and the one that failed moves to the back so it does not head every sweep.

The judge's rationale is stored for the maintainers and never returned by the API: it quotes both users' views and memories.

## Run it

```bash
docker run -d --name pothos-pg -p 5432:5432 -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=pothos postgres:16
cp .env.example .env            # fill `DATABASE_URL` and `POTHOS_CALLER_SECRET`; `ENGINE_*` only if you want the sweeper
cargo run -- migrate
cargo run -- serve
```

`migrate` must run on a direct connection, not through a transaction pooler — it sets `search_path` as a startup parameter so the migrator's bookkeeping table lands in the `pothos` schema. `serve` refuses to start on a database that `migrate` has not brought to this version.

`serve` must connect as the role that owns the `pothos` tables (the one that ran `migrate`): row-level security is enabled with no policies, so any other role sees no rows.

The sweeper needs [eros-engine](https://github.com/etherfunlab/eros-engine) **v3.3 or later**. Its streams open with these secrets, at least 32 bytes each; the first is required, the second optional:

| On the engine | Here | Opens |
|---|---|---|
| `INSIGHTS_EXPORT_SECRET` | `ENGINE_EXPORT_SECRET` | memories and the two deletion streams |
| `VIEWS_EXPORT_SECRET` | `ENGINE_VIEWS_SECRET` | views |

- The engine also needs a `[tasks.view_extraction]` section in its model config. Without it every exported `level` is `null` and no view is used.
- Without `ENGINE_VIEWS_SECRET` the views step is skipped, and with no views mirrored every score is geography alone.
- An engine without `VIEWS_EXPORT_SECRET` answers 404 on the views stream, or 403 when it has a master secret set. A wrong secret is a 403 too.

Without both `ENGINE_BASE_URL` and `ENGINE_EXPORT_SECRET` the sweeper stays off; setting only one refuses boot, as does `ENGINE_VIEWS_SECRET` without the pair. The service then ranks whatever is already mirrored.

`LLM_BASE_URL`, `LLM_API_KEY` and `LLM_MODEL` work the same way, all or none; the concept and judge steps run only inside the sweeper. Without a model no view is filed under a topic, so every score is geography alone even with all views mirrored; only topics filed earlier, while a model was set, still count. What the two steps send includes sexual preferences and political and religious positions, so choose the provider accordingly. `LLM_EXTRA_BODY`, a JSON object, is merged into every model request for provider-specific fields; `model`, `messages` and `temperature` stay pothos's, and setting it without the three `LLM_*` refuses boot. `JUDGE_MODEL` replaces the model name for the judge. Each attempt waits up to 300 s for a judge reply and 60 s for a concept reply; a 5xx or a timeout is retried at most twice.

### Container image

Each `v*` tag publishes `ghcr.io/etherfunlab/pothos-heart:<version>` (and `:latest`), built from `docker/Dockerfile` for `linux/amd64`. The entrypoint is the binary and the default command is `serve`; run `migrate` as a release step before a new version serves. The image listens on `0.0.0.0:8090` and reads `pothos.toml` from `/app`; mount another file and set `POTHOS_WEIGHTS` to change the weights.

- `migrate` needs a direct database connection, as above; `serve` can use any connection as the owning role.
- Run one instance with the sweeper on. A platform that stops idle machines also stops the sweeper, so keep that instance running.
- `GET /healthz` is the health check.

## Upgrading

### From 0.8.0

Run `migrate`, then `serve`. No setting changes where every instance already reads the same `pothos.toml`, and the engine stays at v3.3 or later.

- **Migration `0008`** adds one table, `pothos.applied_settings`, which holds the set of switched-on categories, and changes nothing else.
- **The first start clears the verdicts once**, because it has no stored set to compare with. It logs "the set of open categories changed; every verdict is cleared" with `previous=none stored` and the number deleted as `verdicts=…`. `chemistry` is `null` until the pairs are judged again, as candidates requests queue them.
- **Every instance must have the same categories switched on.** From 0.8.1 every `serve` start applies its set, an instance with `SWEEP_DISABLED=1` included. An instance whose set differs from that of the instance that sweeps clears the verdicts when it starts after it, and the judge then judges nothing until the sweeping instance is restarted. A platform that stops and starts idle machines repeats this.
- **Do not switch a category in the same step.** 0.8.0 stores verdicts without checking the set, so a 0.8.0 instance that is still sweeping can store one made under the old set after 0.8.1 has cleared them. The simple path is to upgrade with the file as it is and switch the category at a later restart, once no 0.8.0 instance runs. To do both at once, stop every 0.8.0 instance before 0.8.1 starts.
- **An unknown path** answers `404` with the `not_found` body whether or not the caller secret is sent. 0.8.0 answered `403 forbidden` without the secret, and a `404` with no body when it was sent.

**Rolling back to 0.8.0** works with `serve`, which runs against the migrated database. That image's `migrate` fails, because the database holds a migration it does not know, so skip the release step. 0.8.0 neither reads nor writes the stored set: turning a category off or on clears nothing there.

When going back to 0.8.0, stop 0.8.1 and run `UPDATE pothos.applied_settings SET open_categories = NULL`. The next 0.8.1 start then clears the verdicts once, whatever was switched in between; stop 0.8.0 before it. To delete them by hand instead, keep this order: stop 0.8.0, run `DELETE FROM pothos.pair_verdicts`, start 0.8.1.

### From 0.7

Migration `0007` cannot be undone, and 0.7 does not run against a migrated database. Going back means restoring a backup. Do steps 1 to 3 before `migrate`: it reads only `DATABASE_URL`, so it commits `0007` even where `serve` then refuses to boot on a 0.7 `pothos.toml`.

Stop every 0.7 instance before 0.8 sweeps the same database. 0.7 skips `view` tombstones but still moves the row-deletion cursor, which both versions share, past them, so a view deleted at the engine could stay mirrored here.

1. **Export what you want to keep.** `0007` drops the tables behind autobio (`autobio_entries`, `autobio_state` and the three `autobio_*_sources`), the facts mirror (`fact_mirror`, `fact_cursor`) and the insights mirror (`insight_mirror`, `sync_cursor`, `observed_phrases`, `phrase_decisions`, `phrase_concepts`). It also empties the concept vocabulary, the verdicts and the judge queue. `match_profiles` and `memory_mirror` stay as they are.
2. **Rewrite `pothos.toml`.** `[weights]` takes the seven categories and `geo`, all required, in place of `interests`, `personality_traits` and `geo`; a 0.7 file refuses boot. `[judge] language` replaces `[autobio] language`, which is ignored.
3. **Set `ENGINE_VIEWS_SECRET`**, at least 32 bytes. `ENGINE_FACTS_SECRET`, `AUTOBIO_MAX_PER_TICK`, `AUTOBIO_MIN_INTERVAL_SECS`, `AUTOBIO_MAX_MATERIAL_PER_CALL` and `AUTOBIO_MODEL` are no longer read and can be removed. Set `LLM_*` if it is not set: 0.7 compared phrases literally without a model, while 0.8 scores on geography alone without one.
4. **Run `migrate`, then `serve`.**
5. **Upgrade the engine to v3.3**, before or after this service. An older engine answers 404 on the views stream, and scores are geography alone until it is upgraded. The engine needs two settings:
   - `VIEWS_EXPORT_SECRET`, at least 32 bytes and equal to `ENGINE_VIEWS_SECRET` here.
   - A `[tasks.view_extraction]` section in its model config. Without it every exported `level` is `null` and no view is used. When the section is added after the views were mirrored, their levels arrive with the next re-walk; `UPDATE pothos.view_cursor SET full_walk_at = NULL` makes the next sweep a re-walk. Neither happens with `VIEWS_REWALK_SECS=0`.
6. **Change the callers.**
   - `GET /v1/autobio/{user_id}` and `DELETE /v1/autobio/{user_id}/entries/{entry_id}` are gone.
   - In a candidate, `shared_concepts` (labels by category) replaces `shared_interests` and `shared_traits`, and `scores` has the seven categories and `geo`.
   - `reason` is `"no_views_yet"` instead of `"no_insights_yet"`, and the candidate list is no longer empty with it.
   - Deal-breakers no longer exclude anyone; a conflict shows as the judge's `poor`.

`chemistry` is `null` for every pair at first; pairs are queued again by candidates requests once both users have a usable view.

**Check that it worked.** At boot the log says "mirror sweeper on" with `views=true models=true`. The first sweep that finds views logs "views sweep" with `rows=…`, and, once a pool member has a usable view, "concept step" with `decided=…`. "judge step" follows after candidates requests have queued pairs. A step with nothing to do logs at debug level only. These warnings point at what to correct:

| Warning | Meaning |
|---|---|
| "ENGINE_VIEWS_SECRET is not set: views are not read, and with none mirrored scores are geography only" | At boot: step 3 was missed. |
| "the engine has no views export: is it v3.3 or later, with VIEWS_EXPORT_SECRET set?" | The views stream answered 404. |
| "the views export refused the secret; skipped" | The views stream answered 403: `VIEWS_EXPORT_SECRET` differs from `ENGINE_VIEWS_SECRET`, or is not set on an engine that has a master secret. |
| "no mirrored view has a level, so none is usable; the engine computes levels only with a [tasks.view_extraction] section in its model config" | The views arrive, but the engine has no such section. Once it is added, the warning stops as soon as one view arrives with a level, which can be the next sweep; the views mirrored earlier get theirs with the next re-walk. Step 5 says how to force one. |
| "the engine turned the … stream away; check that ENGINE_BASE_URL is the engine, that the engine is v3.3 or later, and that INSIGHTS_EXPORT_SECRET is set there and equals ENGINE_EXPORT_SECRET here" | The `erasure`, `row-deletion` or `memories` stream answered 403 or 404. |
| "a deletion stream failed; the model steps are skipped this sweep" | The erasure or the row-deletion stream could not be read; the warning about that stream says why. No view is filed and no pair judged until both can be read. |

This counts the mirrored views by level; only `mid` and `high` can be used:

```sql
SELECT level, count(*) FROM pothos.view_mirror GROUP BY 1;
```

**If it goes wrong**, `SWEEP_DISABLED=1` holds the service where it is: nothing is mirrored and nothing is sent to a model, while the API goes on answering from what is stored. Profile calls still write, and with `LLM_*` set candidates requests still write `judge_queue`.

## API

Every `/v1/*` call needs `x-pothos-caller-secret: <POTHOS_CALLER_SECRET>`. This is a service-to-service API: end users never call it, and their identity system is not this service's business.

```
PUT    /v1/profiles/{user_id}            push hard attributes (creates pool membership)
DELETE /v1/profiles/{user_id}            leave the pool
GET    /v1/match/candidates/{user_id}    ranked candidates, limit clamped to 1..=100 (default 20)
GET    /healthz                          public
```

Any other path answers `404` with `{"error":"not_found","message":"no such route"}`, with or without the secret.

`PUT /v1/profiles/{user_id}` body:

```json
{ "gender": "f", "seeking_genders": ["m"], "birth_date": "1996-04-02",
  "country": "SG", "region": null, "city": "Singapore",
  "age_min": 25, "age_max": 40, "active": true }
```

`seeking_genders` is already expanded by the caller — this service never maps an orientation label to genders; that is a cultural and product decision, not an engine's. `gender` and `seeking_genders` are case-insensitive labels, stored lowercase. `age_min` / `age_max` are the user's own age window for candidates, applied both ways in the hard filter; either side may stand alone, each must be within 1–130 and `age_min` must not exceed `age_max` (400 otherwise). PUT replaces every field: an omitted optional field becomes null and an omitted `active` resets to `true`. Unknown keys are rejected (400).

`active: false` keeps the row but takes the user out of the pool: they drop out of everyone's candidates and get `404 not_in_pool` from `/v1/match/candidates`. `DELETE` of a user with no profile row is also `404 not_in_pool`.

`GET /v1/match/candidates/{user_id}` response:

```json
{
  "user_id": "…",
  "reason": null,
  "candidates": [
    { "user_id": "…", "score": 0.52,
      "scores": { "values": 0.0, "love": 0.5, "life": 0.0, "friendship": 0.0,
                  "world": 0.0, "kink": 1.0, "taste": 0.0, "geo": 1.0 },
      "shared_concepts": { "kink": ["power exchange", "praise"], "love": ["marriage"] },
      "geo_match": "city",
      "chemistry": "promising" }
  ]
}
```

- `shared_concepts` says both users have a view on these topics; it does not say they agree. Labels can be sexual; whether to show them is the product layer's call. They are topic labels, not either person's own words, and a category with nothing shared is left out.
- `scores` always lists the seven categories and `geo`; a category that is off is 0.
- `geo_match` is the finest level that matches (`city`, `region` or `country`), `null` when the countries differ or one is unknown.
- `chemistry` is the judge's grade, `null` until judged.
- `reason` is `"no_views_yet"` when the user has no usable view yet. The candidates are still there, scored on geography alone.
- The list is cut to `limit` by score and then reordered by grade. A `limit` below `JUDGE_TOP_K` queues only the pairs it returns.
- A user who was never pushed, or is `active: false`, is `404 not_in_pool`.

The OpenAPI document: `cargo run -- print-openapi`.

## Data lifecycle

**When deletions at the engine arrive.** They are applied at the start of each sweep. A sweep lasts as long as its model steps, and the next one starts `SWEEP_INTERVAL_SECS` after it ends, so "the next sweep" below can be that far away, and a model step already running can still read what was deleted meanwhile. When either deletion stream fails, that sweep skips its model steps.

**Leaving the pool.** `DELETE /v1/profiles/{user_id}` removes the hard attributes, every verdict and queued pair naming the user, and the topic decisions of their views. The mirrored engine data stays; a user who joins again has their views filed again on the next sweeps. `active: false` deletes nothing: the user's data stops going to the model, a queued pair naming them is dropped when its turn comes, and everything is used again once they are back.

**Erasure.** When the engine erases a user (`POST /svc/v1/users/{user_id}/erase` there), the next sweep drops their mirrored views with the topic decisions, their mirrored memories, and every verdict and queued pair naming them. The `match_profiles` row, being the product layer's, stays. So a product layer deleting an account calls both: the engine's erase endpoint and `DELETE /v1/profiles/{user_id}` here, in either order.

**Single rows.** A view or memory is deleted at the engine, which has the owner routes for it; this service takes no delete of its own and follows on the next sweep. The mirrored row goes, a view's topics with it, and its id is kept so a changes page that arrives late cannot bring it back. If the row was a confident view or a usable memory, every verdict naming its owner is deleted; queued pairs stay. A tombstone whose `kind` is neither `view` nor `memory` is skipped.

**What these do not reach.** A topic label coined from someone's view stays in the vocabulary, which goes with every concept call; it names a topic, not the view it came from. A memory the engine lost with a hard-deleted session is never announced and stays mirrored until the user is erased.

**Races.** Pool membership is checked right before each model call; a call that is retried resends the same text. Whatever a model answers about a user who has left meanwhile is discarded: topic decisions and verdicts are written only while the users concerned are in the pool, under a lock on their profile rows in the same transaction. Queueing a pair takes the same lock, so a candidates request that races a leave cannot queue a pair naming the user who left.

## Configuration

Environment variables are listed in [`.env.example`](.env.example). `POTHOS_CALLER_SECRET` must be at least 32 bytes; a shorter one refuses boot. `JUDGE_MAX_PER_TICK=0` turns the judge step off; with `LLM_*` set, candidates requests still queue pairs, and cached grades still show and reorder the list. `pothos.toml` holds the weights, the geo credits, `[concepts] label_language` and `[judge] language` (the language of the judge's rationale, default `en`).

## Development

```bash
createdb -h localhost -U postgres pothos_test
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/pothos_test
cargo test
cargo clippy --all-targets -- -D warnings
```

`cargo test` needs the database named in `DATABASE_URL` to exist (the `createdb` above); the harness creates throwaway databases on that server.

## License

MIT.
