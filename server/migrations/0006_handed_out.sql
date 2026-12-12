-- 0006: what was handed out is not kept (docs/guidelines/keys.md K3;
-- ARCHITECTURE.md D4, §7). A contact token is a row for as long as it can
-- be used: the claim that spends a `once` token deletes it and the sweeper
-- deletes an ended one, so spent_at has nothing left to say and a selector
-- is free again once its token is gone. A claimed key package keeps its row,
-- which is what a welcome names, and gives up its bytes: empty bytes mean
-- handed out, since a package is never stored empty. The index is the
-- sweeper's.
DELETE FROM contact_tokens WHERE spent_at IS NOT NULL;
ALTER TABLE contact_tokens DROP COLUMN spent_at;
CREATE INDEX contact_tokens_ends ON contact_tokens(expires_at) WHERE expires_at IS NOT NULL;

UPDATE key_packages SET bytes = x'' WHERE claimed_at IS NOT NULL;
