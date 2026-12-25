-- pothos-heart v0.8.1. The categories that were switched on at the last
-- `serve` start, so a start with a different set can clear the verdicts made
-- under the old one. One row, ever. NULL: no start has stored a set yet.
CREATE TABLE pothos.applied_settings (
    id              SMALLINT PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    open_categories TEXT[],
    applied_at      TIMESTAMPTZ
);
INSERT INTO pothos.applied_settings DEFAULT VALUES;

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
ALTER TABLE pothos.applied_settings ENABLE ROW LEVEL SECURITY;
