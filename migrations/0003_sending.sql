ALTER TABLE tenants
    ADD COLUMN daily_recipients integer NOT NULL DEFAULT 1000 CHECK (daily_recipients >= 0),
    ADD COLUMN sent_on date,
    ADD COLUMN sent_recipients integer NOT NULL DEFAULT 0;

-- Each credential change gets a new private Maddy socket. A job can only reach
-- the relay configuration that is current in the database.
ALTER TABLE relay_settings ADD COLUMN version uuid NOT NULL DEFAULT gen_random_uuid();

CREATE TABLE sends (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    send_id uuid NOT NULL DEFAULT gen_random_uuid(),
    key_id uuid NOT NULL,
    idempotency_key text NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 255),
    request_digest bytea NOT NULL CHECK (octet_length(request_digest)=32),
    recipients text[] NOT NULL CHECK (cardinality(recipients) BETWEEN 1 AND 50),
    -- Dropped once the outcome is final. An unknown outcome keeps it for a manual retry.
    content jsonb,
    status text NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued','submitting','accepted','failed','unknown')),
    error text,
    smtp_code integer,
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp()+interval '24 hours',
    lease_id uuid,
    lease_expires_at timestamptz,
    -- Committed before the message leaves the worker. After this point a lost
    -- response cannot be distinguished from acceptance.
    data_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,send_id),
    UNIQUE (tenant_id,mailbox_id,idempotency_key),
    FOREIGN KEY (tenant_id,mailbox_id) REFERENCES mailboxes,
    FOREIGN KEY (tenant_id,key_id) REFERENCES api_keys,
    CHECK ((status='submitting') = (lease_id IS NOT NULL)),
    CHECK ((lease_id IS NULL) = (lease_expires_at IS NULL)),
    CHECK (content IS NOT NULL OR status IN ('accepted','failed'))
);
CREATE INDEX sends_due ON sends(next_attempt_at) WHERE status='queued';
CREATE INDEX sends_leased ON sends(lease_expires_at) WHERE status='submitting';

CREATE TABLE send_events (
    tenant_id uuid NOT NULL,
    provider text NOT NULL CHECK (provider IN ('resend','ses')),
    event_id text NOT NULL,
    recipient text NOT NULL,
    send_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('sent','delivered','delayed','bounced','complained','failed')),
    occurred_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id,provider,event_id,recipient),
    FOREIGN KEY (tenant_id,send_id) REFERENCES sends
);
CREATE INDEX send_events_job ON send_events(tenant_id,send_id,recipient,occurred_at);

CREATE TABLE suppressions (
    tenant_id uuid NOT NULL REFERENCES tenants,
    address text NOT NULL CHECK (address = lower(address)),
    reason text NOT NULL CHECK (reason IN ('bounced','complained','manual')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,address)
);

CREATE TABLE callback_settings (
    tenant_id uuid NOT NULL REFERENCES tenants,
    provider text NOT NULL CHECK (provider IN ('resend','ses')),
    topic_arn text,
    encrypted_secret bytea,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id,provider),
    CHECK ((provider='ses') = (topic_arn IS NOT NULL)),
    CHECK ((provider='resend') = (encrypted_secret IS NOT NULL))
);

DO $$
DECLARE tbl text;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['sends','send_events','suppressions','callback_settings']
    LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',tbl);
        EXECUTE format('CREATE POLICY isolation ON %I USING
          (tenant_id = nullif(current_setting(''fay.tenant'', true), '''')::uuid)',tbl);
    END LOOP;
END $$;

-- The worker has no tenant until it holds a job. Return identifiers only. The
-- job itself is read inside the tenant's own row-security context.
CREATE FUNCTION fay_claim_send() RETURNS TABLE(tenant uuid,send uuid,lease uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    -- A worker died. Requeue only when the message cannot have left it.
    UPDATE public.sends s SET
        status=CASE WHEN data_at IS NULL THEN 'queued'
            WHEN EXISTS(SELECT 1 FROM public.send_events e WHERE e.tenant_id=s.tenant_id AND e.send_id=s.send_id)
            THEN 'accepted' ELSE 'unknown' END,
        error=CASE WHEN data_at IS NULL THEN 'worker_interrupted' ELSE 'response_lost' END,
        content=CASE WHEN data_at IS NOT NULL AND EXISTS(SELECT 1 FROM public.send_events e
            WHERE e.tenant_id=s.tenant_id AND e.send_id=s.send_id) THEN NULL ELSE content END,
        lease_id=NULL,lease_expires_at=NULL,updated_at=clock_timestamp()
        WHERE status='submitting' AND lease_expires_at<clock_timestamp();
    -- Two slots per tenant keep one slow relay from occupying every worker.
    RETURN QUERY UPDATE public.sends s SET status='submitting',attempts=s.attempts+1,data_at=NULL,
        lease_id=gen_random_uuid(),lease_expires_at=clock_timestamp()+interval '10 minutes',
        updated_at=clock_timestamp()
        WHERE (s.tenant_id,s.send_id)=(
            SELECT q.tenant_id,q.send_id FROM public.sends q
            WHERE q.status='queued' AND q.next_attempt_at<=clock_timestamp()
            AND (SELECT count(*) FROM public.sends b WHERE b.status='submitting' AND b.tenant_id=q.tenant_id)<2
            ORDER BY q.next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING s.tenant_id,s.send_id,s.lease_id;
END $$;
REVOKE ALL ON FUNCTION fay_claim_send() FROM PUBLIC;
