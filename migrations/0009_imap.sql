-- IMAP access. A message keeps its cursor ID as its IMAP UID, so UIDs never
-- change and are never reused. Flags are a bit set: 1 seen, 2 answered,
-- 4 flagged, 8 deleted, 16 draft.
ALTER TABLE mail
    ADD COLUMN flags smallint NOT NULL DEFAULT 0 CHECK (flags BETWEEN 0 AND 31),
    -- The mailbox change counter when flags or state last changed.
    ADD COLUMN modseq bigint NOT NULL DEFAULT 0;

-- A removed message keeps its row, so its ID stays taken and its event stays
-- valid. "removing" has given back its quota and still has an object to delete.
ALTER TABLE mail DROP CONSTRAINT mail_state_check, DROP CONSTRAINT mail_check;
ALTER TABLE mail ADD CONSTRAINT mail_state_check
    CHECK (state IN ('uploading','discard','held','ready','removing','removed'));
ALTER TABLE mail ADD CONSTRAINT mail_check
    CHECK ((state IN ('ready','removing','removed')) = (email_id IS NOT NULL));
-- A retried delivery of mail that was already removed stays removed.
DROP INDEX mail_retry;
CREATE INDEX mail_retry ON mail(tenant_id,mailbox_id,checksum,received_at)
    WHERE state IN ('ready','held','removing','removed');
CREATE INDEX mail_changes ON mail(tenant_id,mailbox_id,modseq) WHERE modseq > 0;
CREATE INDEX mail_removing ON mail(received_at) WHERE state='removing';

ALTER TABLE mailboxes
    ADD COLUMN imap boolean NOT NULL DEFAULT false,
    ADD COLUMN modseq bigint NOT NULL DEFAULT 0,
    ADD COLUMN uid_validity integer NOT NULL
        DEFAULT greatest(1, (extract(epoch FROM clock_timestamp())::bigint % 2147483647)::integer);

ALTER TABLE api_keys DROP CONSTRAINT api_keys_scope_check;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_scope_check
    CHECK (scope IN ('admin','mail:read','mail:send','mail:imap'));

-- Wake IMAP sessions of the mailbox when mail arrives, changes or goes. The
-- payload is an internal ID only.
CREATE FUNCTION fay_mail_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('fay_mail', NEW.mailbox_id::text);
    RETURN NULL;
END $$;
CREATE TRIGGER mail_changed AFTER UPDATE OF flags,state ON mail
    FOR EACH ROW WHEN (NEW.email_id IS NOT NULL) EXECUTE FUNCTION fay_mail_changed();
