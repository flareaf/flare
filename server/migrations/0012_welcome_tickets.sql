-- A key package reference serves one welcome (docs/guidelines/keys.md K11).
-- An ordinary package's row is deleted by the welcome that names it. A
-- last-resort package is handed out again and again, so every claim that
-- hands it out leaves one ticket here, a welcome uses one up, and a ticket
-- nobody used is swept 30 days after its claim.
CREATE TABLE welcome_tickets (
    ref        TEXT    NOT NULL,
    claimed_at INTEGER NOT NULL
);

CREATE INDEX welcome_tickets_by_ref ON welcome_tickets (ref, claimed_at);
CREATE INDEX welcome_tickets_by_age ON welcome_tickets (claimed_at);
