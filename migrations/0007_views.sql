-- pothos-heart v0.8. The engine's views take the place of its fact ledger and
-- its profile: a mirror of views with its cursor, the concept decision of each
-- view, and one definition of which mirrored memories are used. Everything
-- built on the retired streams goes, rows included; nothing is converted.

-- One view of a user, as exported. id is the engine's view id. level is the
-- engine's confidence when the row was last read: past | low | mid | high, or
-- NULL when the engine computed none. recorded_at is this service's clock: the
-- last time category, statement or level changed here.
CREATE TABLE pothos.view_mirror (
    id                UUID PRIMARY KEY,
    user_id           UUID NOT NULL,                       -- ownership column, no FK
    category          TEXT NOT NULL,
    statement         TEXT NOT NULL,
    level             TEXT,
    engine_updated_at TIMESTAMPTZ NOT NULL,
    recorded_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_view_mirror_user ON pothos.view_mirror (user_id);

-- Keyset position in the views export. One row, ever. full_walk_at: when a
-- walk from the start last reached the end of the stream.
CREATE TABLE pothos.view_cursor (
    id              SMALLINT PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    last_updated_at TIMESTAMPTZ,
    last_id         UUID,
    synced_at       TIMESTAMPTZ,
    full_walk_at    TIMESTAMPTZ
);
INSERT INTO pothos.view_cursor DEFAULT VALUES;

-- A view's concept decision. A row with no view_concepts rows means
-- "decided: takes no part in matching".
CREATE TABLE pothos.view_decisions (
    view_id    UUID PRIMARY KEY REFERENCES pothos.view_mirror (id) ON DELETE CASCADE,
    model      TEXT NOT NULL,
    decided_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE pothos.view_concepts (
    view_id UUID NOT NULL REFERENCES pothos.view_decisions (view_id) ON DELETE CASCADE,
    concept TEXT NOT NULL REFERENCES pothos.concepts (label) ON DELETE CASCADE ON UPDATE CASCADE,
    PRIMARY KEY (view_id, concept)
);
CREATE INDEX idx_view_concepts_concept ON pothos.view_concepts (concept);

DROP VIEW pothos.user_concepts;
DROP VIEW pothos.autobio_versions;
DROP TABLE pothos.autobio_observed_sources;
DROP TABLE pothos.autobio_memory_sources;
DROP TABLE pothos.autobio_fact_sources;
DROP TABLE pothos.autobio_entries;
DROP TABLE pothos.autobio_state;
DROP TABLE pothos.phrase_concepts;
DROP TABLE pothos.phrase_decisions;
DROP TABLE pothos.observed_phrases;
DROP TABLE pothos.insight_mirror;
DROP TABLE pothos.sync_cursor;
DROP TABLE pothos.fact_mirror;
DROP TABLE pothos.fact_cursor;

-- The vocabulary starts over: its labels named profile phrases. Verdicts and
-- queued pairs go because a version now means something else.
DELETE FROM pothos.concepts;
DELETE FROM pothos.pair_verdicts;
DELETE FROM pothos.judge_queue;
DELETE FROM pothos.row_tombstones WHERE kind = 'fact';

-- The mirrored memories this service uses, each under the domain it is read
-- as. A label outside this list, or none, leaves the row unused.
CREATE VIEW pothos.usable_memories AS
SELECT id, user_id, content, domain, engine_created_at, recorded_at
FROM (
    SELECT m.id, m.user_id, m.content, m.engine_created_at, m.recorded_at,
           CASE lower(btrim(m.metadata ->> 'domain', E' \t\n\x0B\f\r'))
               WHEN 'romance'       THEN 'romance'
               WHEN 'limit'         THEN 'limit'
               WHEN 'other'         THEN 'other'
               WHEN 'everyday'      THEN 'everyday'
               WHEN 'lifestyle'     THEN 'everyday'
               WHEN 'hobby'         THEN 'everyday'
               WHEN 'communication' THEN 'everyday'
               WHEN 'technology'    THEN 'everyday'
           END AS domain
    FROM pothos.memory_mirror m
) labelled
WHERE domain IS NOT NULL;

-- Supabase lockdown, guarded so plain Postgres (incl. the test DB) skips it.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'anon') THEN
        REVOKE ALL ON ALL TABLES IN SCHEMA pothos FROM anon;
    END IF;
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'authenticated') THEN
        REVOKE ALL ON ALL TABLES IN SCHEMA pothos FROM authenticated;
    END IF;
END
$$;
ALTER TABLE pothos.view_mirror    ENABLE ROW LEVEL SECURITY;
ALTER TABLE pothos.view_cursor    ENABLE ROW LEVEL SECURITY;
ALTER TABLE pothos.view_decisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE pothos.view_concepts  ENABLE ROW LEVEL SECURITY;
