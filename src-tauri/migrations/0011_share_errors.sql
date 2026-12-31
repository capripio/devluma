-- 0011_share_errors: whether visitors of a shared site see its error details (ADR 0030).
-- Set by every share; only requests that arrive through a tunnel are affected.
ALTER TABLE sites ADD COLUMN share_errors INTEGER NOT NULL DEFAULT 0 CHECK (share_errors IN (0, 1));
