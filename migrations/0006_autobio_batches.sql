-- failures: counted failures in a row (an unreadable reply, a refused request,
-- or a reply that did not arrive whole); each doubles the wait before the next
-- try, and a reply that is read resets it.
-- window_*: a backlog being taken in over several calls. window_until is the
-- recorded_at bound fixed when it began; window_at and window_ref are the sort
-- key of the last material taken in. material_until moves to window_until
-- only when the whole window is done.
-- window_live: true only after a run whose reply was read and that left more
-- of the window to take in. While it is true the next batch does not wait for
-- the interval; every failure clears it.
ALTER TABLE pothos.autobio_state
    ADD COLUMN failures     INT NOT NULL DEFAULT 0,
    ADD COLUMN window_until TIMESTAMPTZ,
    ADD COLUMN window_at    TIMESTAMPTZ,
    ADD COLUMN window_ref   TEXT,
    ADD COLUMN window_live  BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT autobio_state_window_whole
        CHECK (num_nulls(window_until, window_at, window_ref) IN (0, 3)),
    ADD CONSTRAINT autobio_state_window_live_has_window
        CHECK (NOT window_live OR window_until IS NOT NULL);
