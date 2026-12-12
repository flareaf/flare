-- 0009: a claimed key package's row is kept 30 days
-- (docs/guidelines/delivery.md D3; ARCHITECTURE.md D4). The row is what a
-- welcome names, and a claimer who has not committed in the time the
-- server keeps undelivered ciphertext has let the package go: the sweeper
-- then deletes the row. A package nobody claimed and a last-resort
-- package have no claim time and stay. The index is the sweeper's: it
-- holds claimed rows only, oldest claim first.
CREATE INDEX key_packages_claimed ON key_packages(claimed_at) WHERE claimed_at IS NOT NULL;
