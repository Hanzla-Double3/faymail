-- Named on each message, so an SES identity shared with another sender does not
-- need a default configuration set.
ALTER TABLE relay_settings ADD COLUMN configuration_set text,
    ADD CHECK (configuration_set IS NULL OR
        (provider='ses' AND configuration_set ~ '^[A-Za-z0-9_-]{1,64}$'));
