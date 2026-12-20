-- Sending from mail apps over SMTP submission.

-- A mail-app password may also send. Passwords made before this stay
-- read-only, so one given to an archiving tool does not gain that right.
ALTER TABLE api_keys ADD COLUMN can_send boolean NOT NULL DEFAULT false;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_can_send_check
    CHECK (NOT can_send OR scope='mail:imap') NOT VALID;
ALTER TABLE api_keys VALIDATE CONSTRAINT api_keys_can_send_check;

-- Blind copies are kept apart from recipients, which name the To and Cc
-- headers. An older release ignores this column: it neither shows these
-- addresses nor sends to them.
ALTER TABLE sends
    ADD COLUMN bcc text[] NOT NULL DEFAULT '{}' CHECK (cardinality(bcc) <= 50),
    ADD COLUMN origin text NOT NULL DEFAULT 'api' CHECK (origin IN ('api','smtp'));
-- A mail app may send to blind copies only.
ALTER TABLE sends DROP CONSTRAINT sends_recipients_check;
ALTER TABLE sends ADD CONSTRAINT sends_recipients_check
    CHECK (cardinality(recipients) <= 50 AND cardinality(recipients)+cardinality(bcc) BETWEEN 1 AND 50);

-- A mail app learns that a message failed the way it would from any server:
-- a short notice in the sender's inbox. Each row is one address that did not
-- get the message. It is written in the same transaction as the failure and
-- removed once the notice is stored.
CREATE TABLE send_notices (
    tenant_id uuid NOT NULL,
    send_id uuid NOT NULL,
    recipient text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('failed','bounced')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,send_id,recipient),
    FOREIGN KEY (tenant_id,send_id) REFERENCES sends ON DELETE CASCADE
);
CREATE INDEX send_notices_age ON send_notices(created_at);
ALTER TABLE send_notices ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON send_notices USING
    (tenant_id = nullif(current_setting('fay.tenant', true), '')::uuid);

-- The worker refused or gave up on the whole message. An admin closing an
-- unknown send by hand is not a delivery failure.
CREATE FUNCTION fay_notice_failed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO send_notices(tenant_id,send_id,recipient,kind)
        SELECT NEW.tenant_id,NEW.send_id,r,'failed' FROM unnest(NEW.recipients||NEW.bcc) r
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER notice_failed AFTER UPDATE OF status ON sends FOR EACH ROW
    WHEN (NEW.origin='smtp' AND NEW.status='failed' AND OLD.status<>'failed'
        AND NEW.error IS DISTINCT FROM 'resolved_by_admin')
    EXECUTE FUNCTION fay_notice_failed();

-- The provider reported that a recipient's server refused it.
CREATE FUNCTION fay_notice_bounced() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO send_notices(tenant_id,send_id,recipient,kind)
        SELECT NEW.tenant_id,NEW.send_id,NEW.recipient,'bounced' FROM sends s
        WHERE s.tenant_id=NEW.tenant_id AND s.send_id=NEW.send_id AND s.origin='smtp'
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER notice_bounced AFTER INSERT ON send_events FOR EACH ROW
    WHEN (NEW.kind IN ('bounced','failed'))
    EXECUTE FUNCTION fay_notice_bounced();

-- Sends with notices waiting, oldest first. Identifiers only: the notices
-- themselves are read in the tenant's own row-security context.
CREATE FUNCTION fay_pending_notices() RETURNS TABLE(tenant uuid,send uuid)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT tenant_id,send_id FROM public.send_notices
        GROUP BY tenant_id,send_id ORDER BY min(created_at) LIMIT 20
$$;
REVOKE ALL ON FUNCTION fay_pending_notices() FROM PUBLIC;
