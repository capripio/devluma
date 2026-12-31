-- 0008 — Extra domains of a site (JSON array of normalized names), served exactly like its
-- main domain. Uniqueness across sites is checked by the site service, as for `domain`.
ALTER TABLE sites ADD COLUMN aliases TEXT NOT NULL DEFAULT '[]';
