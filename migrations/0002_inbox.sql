ALTER TABLE mailboxes ADD COLUMN last_email_id bigint NOT NULL DEFAULT 0;

-- The private LMTP process needs a tenant before it can enter an RLS transaction.
-- Only return the route for an exact envelope address. Inactive addresses remain
-- mapped so previously queued deliveries can be held safely.
CREATE FUNCTION fay_route(recipient text) RETURNS TABLE(tenant_id uuid,mailbox_id uuid)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT m.tenant_id,m.mailbox_id FROM public.mailboxes m
      JOIN public.domains d USING(tenant_id,domain)
      WHERE m.address=recipient AND d.verified_at IS NOT NULL
$$;
REVOKE ALL ON FUNCTION fay_route(text) FROM PUBLIC;

CREATE TABLE mail (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    object_id uuid NOT NULL,
    backend text NOT NULL CHECK (backend IN ('local','s3')),
    state text NOT NULL DEFAULT 'uploading' CHECK (state IN ('uploading','discard','held','ready')),
    email_id bigint CHECK (email_id > 0),
    received_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    checksum bytea NOT NULL CHECK (octet_length(checksum)=32),
    envelope_from text NOT NULL,
    metadata jsonb NOT NULL,
    PRIMARY KEY (tenant_id, mailbox_id, object_id),
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes,
    CHECK ((state='ready') = (email_id IS NOT NULL)),
    UNIQUE (tenant_id,mailbox_id,email_id)
);
CREATE INDEX mail_retry ON mail(tenant_id,mailbox_id,checksum,received_at)
    WHERE state IN ('ready','held');
CREATE INDEX mail_recovery ON mail(tenant_id,received_at) WHERE state='held';
CREATE INDEX mail_staging ON mail(received_at) WHERE state IN ('uploading','discard');

-- Durable notification outbox. Dispatch is a later phase.
CREATE TABLE mail_events (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    email_id bigint NOT NULL,
    event_id uuid NOT NULL DEFAULT gen_random_uuid(),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,mailbox_id,email_id),
    FOREIGN KEY (tenant_id,mailbox_id,email_id) REFERENCES mail(tenant_id,mailbox_id,email_id)
);
ALTER TABLE mail ENABLE ROW LEVEL SECURITY;
ALTER TABLE mail_events ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON mail USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);
CREATE POLICY isolation ON mail_events USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- Caller holds the tenant lock. All quota consumers lock tenant before mailbox.
CREATE FUNCTION fay_promote(t uuid, m uuid, obj uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    available bigint;
    bytes bigint;
    cursor_id bigint;
BEGIN
    SELECT quota_bytes-used_bytes INTO STRICT available FROM tenants WHERE tenant_id=t FOR UPDATE;
    SELECT size_bytes INTO STRICT bytes FROM mail WHERE tenant_id=t AND mailbox_id=m
        AND object_id=obj AND state IN ('uploading','held') FOR UPDATE;
    IF available < bytes THEN RETURN false; END IF;
    UPDATE mailboxes SET last_email_id=last_email_id+1, used_bytes=used_bytes+bytes
        WHERE tenant_id=t AND mailbox_id=m AND active
        AND (quota_bytes IS NULL OR quota_bytes-used_bytes>=bytes)
        RETURNING last_email_id INTO cursor_id;
    IF NOT FOUND THEN RETURN false; END IF;
    UPDATE tenants SET used_bytes=used_bytes+bytes WHERE tenant_id=t;
    UPDATE mail SET email_id=cursor_id,state='ready' WHERE tenant_id=t AND mailbox_id=m AND object_id=obj;
    INSERT INTO mail_events(tenant_id,mailbox_id,email_id) VALUES(t,m,cursor_id);
    RETURN true;
END $$;
REVOKE ALL ON FUNCTION fay_promote(uuid,uuid,uuid) FROM PUBLIC;

-- A runtime worker may remove only explicitly discarded objects.
CREATE POLICY discard_only ON mail AS RESTRICTIVE FOR DELETE USING (state='discard');
