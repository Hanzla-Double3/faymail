-- The oldest migration a FayMail version must include to run on this schema.
-- A migration that breaks the previous release raises it to its own number.
-- Releases that only add to the schema leave it, so going back one works.
CREATE TABLE schema_support (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    oldest bigint NOT NULL
);
INSERT INTO schema_support(oldest) VALUES (11);
ALTER TABLE schema_support ENABLE ROW LEVEL SECURITY;
