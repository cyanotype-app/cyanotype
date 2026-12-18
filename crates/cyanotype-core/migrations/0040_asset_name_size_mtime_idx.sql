-- `POST /assets/check/known` (the browser's pre-check, docs/import.md) looks files up by owner, size and modified time, then
-- compares the name on the few rows that match. The name is left out of the index on purpose: a btree entry cannot exceed about
-- 2.7 kB, and a very long file name must never make an upload fail. Rows without a modified time can never match, so they are not indexed.
CREATE INDEX assets_known_idx ON assets (owner_id, size_bytes, file_modified_at) WHERE file_modified_at IS NOT NULL;
