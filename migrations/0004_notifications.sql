ALTER TABLE mailboxes ADD COLUMN notify_mode text NOT NULL DEFAULT 'off'
    CHECK (notify_mode IN ('off','push','webhook'));

-- The version identifies one URL and secret. Changing either is a new destination.
CREATE TABLE webhook_endpoints (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    version uuid NOT NULL DEFAULT gen_random_uuid(),
    url text NOT NULL CHECK (length(url) <= 2048),
    encrypted_secret bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,mailbox_id),
    FOREIGN KEY (tenant_id,mailbox_id) REFERENCES mailboxes
);

-- A subscription works only while the key that registered it is valid.
CREATE TABLE push_subscriptions (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    subscription_id uuid NOT NULL DEFAULT gen_random_uuid(),
    key_id uuid NOT NULL,
    endpoint text NOT NULL CHECK (length(endpoint) <= 2048),
    p256dh bytea NOT NULL CHECK (octet_length(p256dh)=65),
    auth bytea NOT NULL CHECK (octet_length(auth)=16),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,subscription_id),
    UNIQUE (tenant_id,mailbox_id,endpoint),
    FOREIGN KEY (tenant_id,mailbox_id) REFERENCES mailboxes,
    FOREIGN KEY (tenant_id,key_id) REFERENCES api_keys
);

CREATE TABLE notification_jobs (
    tenant_id uuid NOT NULL,
    job_id uuid NOT NULL DEFAULT gen_random_uuid(),
    mailbox_id uuid NOT NULL,
    email_id bigint NOT NULL,
    event_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('push','webhook')),
    -- A webhook version or a push subscription.
    destination uuid NOT NULL,
    status text NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued','sending','delivered','exhausted','cancelled')),
    error text,
    http_status integer,
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp()+interval '24 hours',
    lease_id uuid,
    lease_expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,job_id),
    UNIQUE (tenant_id,event_id,destination),
    FOREIGN KEY (tenant_id,mailbox_id,email_id) REFERENCES mail_events,
    CHECK ((status='sending') = (lease_id IS NOT NULL)),
    CHECK ((lease_id IS NULL) = (lease_expires_at IS NULL))
);
CREATE INDEX notification_due ON notification_jobs(next_attempt_at) WHERE status='queued';
CREATE INDEX notification_leased ON notification_jobs(lease_expires_at) WHERE status='sending';
CREATE INDEX notification_history ON notification_jobs(tenant_id,created_at DESC,job_id DESC);
CREATE INDEX sends_history ON sends(tenant_id,mailbox_id,created_at DESC,send_id DESC);

DO $$
DECLARE tbl text;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['webhook_endpoints','push_subscriptions','notification_jobs']
    LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',tbl);
        EXECUTE format('CREATE POLICY isolation ON %I USING
          (tenant_id = nullif(current_setting(''fay.tenant'', true), '''')::uuid)',tbl);
    END LOOP;
END $$;

-- Jobs commit with the event, so a message cannot become visible without them.
-- Runs as the caller, inside its tenant context.
CREATE FUNCTION fay_fan_out() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO notification_jobs(tenant_id,mailbox_id,email_id,event_id,kind,destination)
    SELECT NEW.tenant_id,NEW.mailbox_id,NEW.email_id,NEW.event_id,m.notify_mode,d.id
    FROM mailboxes m CROSS JOIN LATERAL (
        SELECT version AS id FROM webhook_endpoints w
            WHERE m.notify_mode='webhook' AND w.tenant_id=m.tenant_id AND w.mailbox_id=m.mailbox_id
        UNION ALL
        SELECT subscription_id FROM push_subscriptions s JOIN api_keys k USING(tenant_id,key_id)
            WHERE m.notify_mode='push' AND s.tenant_id=m.tenant_id AND s.mailbox_id=m.mailbox_id
            AND k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at>clock_timestamp())
    ) d WHERE m.tenant_id=NEW.tenant_id AND m.mailbox_id=NEW.mailbox_id;
    RETURN NULL;
END $$;
CREATE TRIGGER fan_out AFTER INSERT ON mail_events FOR EACH ROW EXECUTE FUNCTION fay_fan_out();

-- Same shape as fay_claim_send. A lost response is safe to repeat because
-- receivers deduplicate by event ID.
CREATE FUNCTION fay_claim_notification() RETURNS TABLE(tenant uuid,job uuid,lease uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE public.notification_jobs SET status='queued',error='worker_interrupted',
        lease_id=NULL,lease_expires_at=NULL,updated_at=clock_timestamp()
        WHERE status='sending' AND lease_expires_at<clock_timestamp();
    RETURN QUERY UPDATE public.notification_jobs n SET status='sending',attempts=n.attempts+1,
        lease_id=gen_random_uuid(),lease_expires_at=clock_timestamp()+interval '2 minutes',
        updated_at=clock_timestamp()
        WHERE (n.tenant_id,n.job_id)=(
            SELECT q.tenant_id,q.job_id FROM public.notification_jobs q
            WHERE q.status='queued' AND q.next_attempt_at<=clock_timestamp()
            AND (SELECT count(*) FROM public.notification_jobs b WHERE b.status='sending' AND b.tenant_id=q.tenant_id)<4
            ORDER BY q.next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING n.tenant_id,n.job_id,n.lease_id;
END $$;
REVOKE ALL ON FUNCTION fay_claim_notification() FROM PUBLIC;
