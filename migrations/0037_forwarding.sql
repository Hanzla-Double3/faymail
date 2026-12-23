-- Phase 39: auto-forward. Mail that arrives in a mailbox also goes to other
-- addresses: a mailbox of the same account gets it directly, any other address
-- by a send, after it has confirmed once.

-- Off keeps nothing in the inbox once every target has the message.
ALTER TABLE mailboxes ADD COLUMN forward_keep boolean NOT NULL DEFAULT true;

-- Whether the account may forward to addresses outside it. Null: the server's
-- default, which is yes when self-hosted and no when hosted.
ALTER TABLE tenants ADD COLUMN forward_outside boolean;

-- How a message came: null when not by delivery (moved, imported, uploaded),
-- true when only the domain's catch-all took it. An earlier release leaves it
-- null, so after a rollback nothing is queued for forwarding.
ALTER TABLE mail ADD COLUMN caught boolean;

CREATE TABLE forward_targets (
    tenant_id uuid NOT NULL,
    target_id uuid NOT NULL DEFAULT gen_random_uuid(),
    mailbox_id uuid NOT NULL,
    address text NOT NULL CHECK (address = lower(address) AND length(address) <= 254),
    -- The mailbox of the same account behind the address. It needs no confirmation.
    to_mailbox uuid,
    -- asked: waits for the confirmation. paused: a bounce, a complaint or the
    -- operator. stopped: by the person behind the address.
    state text NOT NULL CHECK (state IN ('asked','active','paused','stopped')),
    reason text CHECK (length(reason) <= 200),
    -- The admin key that added it. Its sends are recorded under this key. No
    -- foreign key: deleting an account removes keys before mailboxes.
    created_by uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    asked_at timestamptz,
    confirmed_at timestamptz,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, target_id),
    UNIQUE (tenant_id, mailbox_id, address),
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, to_mailbox) REFERENCES mailboxes ON DELETE CASCADE,
    CHECK (to_mailbox IS NULL OR to_mailbox <> mailbox_id)
);
CREATE INDEX forward_targets_link ON forward_targets(target_id);

-- One message for one target. Claimed by the send worker.
CREATE TABLE forward_jobs (
    tenant_id uuid NOT NULL,
    target_id uuid NOT NULL,
    object_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    -- Finds the message again after a move, which gives it a new object.
    checksum bytea NOT NULL CHECK (octet_length(checksum) = 32),
    -- As it arrived. A move does not carry these over.
    sender text NOT NULL,
    caught boolean NOT NULL,
    -- waiting: not looked at, or over a limit. sent: with the provider.
    -- done: the target has it. kept: not forwarded, so it stays in the inbox.
    state text NOT NULL DEFAULT 'waiting' CHECK (state IN ('waiting','sent','done','kept')),
    reason text CHECK (length(reason) <= 200),
    send_id uuid,
    -- Whether the original stays in the inbox, decided when it arrived. Turning
    -- forward_keep off later never touches mail that is already here.
    keep boolean NOT NULL,
    -- The original left the inbox because keep is off.
    cleared_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    next_attempt_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    lease_expires_at timestamptz,
    PRIMARY KEY (tenant_id, target_id, object_id),
    FOREIGN KEY (tenant_id, target_id) REFERENCES forward_targets ON DELETE CASCADE
);
CREATE INDEX forward_jobs_due ON forward_jobs(next_attempt_at) WHERE state = 'waiting';
CREATE INDEX forward_jobs_send ON forward_jobs(tenant_id, send_id) WHERE send_id IS NOT NULL;
CREATE INDEX forward_jobs_uncleared ON forward_jobs(tenant_id, mailbox_id, object_id)
    WHERE NOT keep AND cleared_at IS NULL;

-- The target a send forwards to. Its content is the stored message, which the
-- worker reads when it sends.
-- forward_stop is the link that stops it: the worker has no key to sign one.
ALTER TABLE sends ADD COLUMN forward_target uuid, ADD COLUMN forward_object uuid,
    ADD COLUMN forward_stop text CHECK (length(forward_stop) <= 400);
-- For the daily limit of each mailbox.
CREATE INDEX sends_forwards ON sends(tenant_id, mailbox_id, created_at) WHERE forward_target IS NOT NULL;

-- What the account's owner is told by email.
CREATE TABLE forward_notices (
    tenant_id uuid NOT NULL,
    notice_id uuid NOT NULL DEFAULT gen_random_uuid(),
    mailbox_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('added','keep_off','paused','stopped','limit')),
    address text,
    reason text CHECK (length(reason) <= 200),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    noticed_at timestamptz,
    PRIMARY KEY (tenant_id, notice_id),
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes ON DELETE CASCADE
);
CREATE INDEX forward_notices_due ON forward_notices(created_at) WHERE noticed_at IS NULL;

DO $$
DECLARE tbl text;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['forward_targets','forward_jobs','forward_notices']
    LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',tbl);
        EXECUTE format('CREATE POLICY isolation ON %I USING
          (tenant_id = nullif(current_setting(''fay.tenant'', true), '''')::uuid)',tbl);
    END LOOP;
END $$;

-- Addresses that asked never to be asked again, for the whole server. The
-- runtime role reaches this table only through the functions. The operator can
-- take an address off.
CREATE TABLE forward_blocks (
    address text PRIMARY KEY CHECK (address = lower(address) AND length(address) <= 254),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
ALTER TABLE forward_blocks ENABLE ROW LEVEL SECURITY;

-- In the transaction that puts the message in the inbox, so none is missed.
CREATE FUNCTION fay_forward_queue() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    -- A target that is paused or has not confirmed gets nothing, so then the
    -- original stays too.
    INSERT INTO public.forward_jobs(tenant_id, target_id, object_id, mailbox_id, checksum, sender, caught, keep)
        SELECT f.tenant_id, f.target_id, m.object_id, m.mailbox_id, m.checksum, m.envelope_from, m.caught,
            b.forward_keep OR EXISTS (SELECT 1 FROM public.forward_targets w WHERE w.tenant_id = m.tenant_id
                AND w.mailbox_id = m.mailbox_id AND w.state IN ('asked','paused'))
        FROM public.mail m JOIN public.mailboxes b USING (tenant_id, mailbox_id)
            JOIN public.forward_targets f
            ON f.tenant_id = m.tenant_id AND f.mailbox_id = m.mailbox_id AND f.state = 'active'
        WHERE m.tenant_id = NEW.tenant_id AND m.mailbox_id = NEW.mailbox_id AND m.email_id = NEW.email_id
            AND m.caught IS NOT NULL
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION fay_forward_queue() FROM PUBLIC;
CREATE TRIGGER forward_queue AFTER INSERT ON mail_events
    FOR EACH ROW EXECUTE FUNCTION fay_forward_queue();

-- Identifiers only, as with sends. A worker that died loses its claim after
-- ten minutes; the send's idempotency key stops a second copy.
CREATE FUNCTION fay_claim_forward() RETURNS TABLE(tenant uuid, target uuid, object uuid)
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.forward_jobs j SET lease_expires_at = clock_timestamp() + interval '10 minutes'
        WHERE (j.tenant_id, j.target_id, j.object_id) = (
            SELECT q.tenant_id, q.target_id, q.object_id FROM public.forward_jobs q
            WHERE q.state = 'waiting' AND q.next_attempt_at <= clock_timestamp()
                AND (q.lease_expires_at IS NULL OR q.lease_expires_at < clock_timestamp())
            ORDER BY q.next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING j.tenant_id, j.target_id, j.object_id
$$;
REVOKE ALL ON FUNCTION fay_claim_forward() FROM PUBLIC;

-- Messages to move to Trash: no copy was wanted when they came, and every
-- target has them. One that any target did not get stays.
CREATE FUNCTION fay_forward_cleared() RETURNS TABLE(tenant uuid, mailbox uuid, object uuid, sum bytea)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT j.tenant_id, j.mailbox_id, j.object_id, j.checksum FROM public.forward_jobs j
        WHERE NOT j.keep AND j.cleared_at IS NULL
        GROUP BY j.tenant_id, j.mailbox_id, j.object_id, j.checksum
        HAVING bool_and(j.state = 'done') LIMIT 100
$$;
REVOKE ALL ON FUNCTION fay_forward_cleared() FROM PUBLIC;

-- What the provider reports about a forwarded message. The first hard bounce
-- or spam complaint pauses the target.
CREATE FUNCTION fay_forward_event() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    f public.forward_targets;
    why text;
BEGIN
    IF NEW.kind = 'delivered' THEN
        UPDATE public.forward_jobs SET state = 'done'
            WHERE tenant_id = NEW.tenant_id AND send_id = NEW.send_id AND state = 'sent';
        RETURN NULL;
    END IF;
    IF NEW.kind IN ('bounced','failed') THEN
        UPDATE public.forward_jobs SET state = 'kept', reason = NEW.kind
            WHERE tenant_id = NEW.tenant_id AND send_id = NEW.send_id AND state = 'sent';
    END IF;
    why := CASE WHEN NEW.kind = 'bounced' AND NEW.reason->>'type' = 'permanent' THEN 'bounced'
        WHEN NEW.kind = 'complained' AND coalesce(NEW.reason->>'type', '') <> 'not-spam' THEN 'complained' END;
    IF why IS NULL THEN RETURN NULL; END IF;
    UPDATE public.forward_targets t SET state = 'paused', reason = why, updated_at = clock_timestamp()
        FROM public.sends s WHERE s.tenant_id = NEW.tenant_id AND s.send_id = NEW.send_id
            AND t.tenant_id = s.tenant_id AND t.target_id = s.forward_target AND t.state = 'active'
        RETURNING t.* INTO f;
    IF FOUND THEN
        INSERT INTO public.audit_events(tenant_id, action, subject)
            VALUES (f.tenant_id, 'forward.paused', f.address);
        INSERT INTO public.forward_notices(tenant_id, mailbox_id, kind, address, reason)
            VALUES (f.tenant_id, f.mailbox_id, 'paused', f.address, why);
    END IF;
    RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION fay_forward_event() FROM PUBLIC;
CREATE TRIGGER forward_event AFTER INSERT ON send_events
    FOR EACH ROW EXECUTE FUNCTION fay_forward_event();

-- A send that ended without the message reaching the provider.
CREATE FUNCTION fay_forward_failed() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE public.forward_jobs SET state = 'kept', reason = left(coalesce(NEW.error, NEW.status), 200)
        WHERE tenant_id = NEW.tenant_id AND send_id = NEW.send_id AND state = 'sent';
    RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION fay_forward_failed() FROM PUBLIC;
CREATE TRIGGER forward_failed AFTER UPDATE ON sends FOR EACH ROW
    WHEN (NEW.forward_target IS NOT NULL AND NEW.status IS DISTINCT FROM OLD.status
        AND NEW.status IN ('failed','cancelled'))
    EXECUTE FUNCTION fay_forward_failed();

-- What a link in our mail does. The API has checked the link's signature, so
-- the target is known without an account. Returns null when there is nothing
-- behind it any more.
CREATE FUNCTION fay_forward_link(p_target uuid, p_action text) RETURNS jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    f public.forward_targets;
    box text;
    next_state text;
BEGIN
    SELECT * INTO f FROM public.forward_targets WHERE target_id = p_target AND to_mailbox IS NULL FOR UPDATE;
    IF NOT FOUND THEN RETURN NULL; END IF;
    SELECT address INTO STRICT box FROM public.mailboxes
        WHERE tenant_id = f.tenant_id AND mailbox_id = f.mailbox_id;
    next_state := CASE
        WHEN p_action = 'confirm' AND f.state = 'asked' AND f.asked_at > clock_timestamp() - interval '7 days'
            AND NOT EXISTS (SELECT 1 FROM public.forward_blocks b WHERE b.address = f.address)
            -- Confirmed, but the operator has switched outside targets off meanwhile.
            THEN CASE WHEN EXISTS (SELECT 1 FROM public.tenants t WHERE t.tenant_id = f.tenant_id
                AND t.forward_outside = false) THEN 'paused' ELSE 'active' END
        WHEN p_action IN ('stop','block') AND f.state <> 'stopped' THEN 'stopped'
        ELSE f.state END;
    IF p_action = 'block' THEN
        INSERT INTO public.forward_blocks(address) VALUES (f.address) ON CONFLICT DO NOTHING;
        -- Every account's targets with this address, not only this one.
        UPDATE public.forward_targets SET state = 'stopped', reason = 'blocked', updated_at = clock_timestamp()
            WHERE address = f.address AND to_mailbox IS NULL AND state <> 'stopped' AND target_id <> f.target_id;
    END IF;
    IF next_state <> f.state THEN
        UPDATE public.forward_targets SET state = next_state, updated_at = clock_timestamp(),
            confirmed_at = CASE WHEN p_action = 'confirm' THEN clock_timestamp() ELSE confirmed_at END,
            reason = CASE WHEN p_action = 'block' THEN 'blocked' WHEN next_state = 'stopped' THEN 'stopped'
                WHEN next_state = 'paused' THEN 'operator' END
            WHERE tenant_id = f.tenant_id AND target_id = f.target_id;
        INSERT INTO public.audit_events(tenant_id, action, subject)
            VALUES (f.tenant_id, CASE next_state WHEN 'stopped' THEN 'forward.stopped' ELSE 'forward.confirmed' END, f.address);
        IF next_state = 'stopped' THEN
            INSERT INTO public.forward_notices(tenant_id, mailbox_id, kind, address)
                VALUES (f.tenant_id, f.mailbox_id, 'stopped', f.address);
        END IF;
    END IF;
    RETURN jsonb_build_object('state', next_state, 'address', f.address, 'mailbox', box,
        'expired', f.state = 'asked' AND f.asked_at <= clock_timestamp() - interval '7 days');
END $$;
REVOKE ALL ON FUNCTION fay_forward_link(uuid, text) FROM PUBLIC;

CREATE FUNCTION fay_forward_blocked(p_address text) RETURNS boolean
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT EXISTS (SELECT 1 FROM public.forward_blocks WHERE address = p_address)
$$;
REVOKE ALL ON FUNCTION fay_forward_blocked(text) FROM PUBLIC;

-- For the platform console and the command line.
CREATE FUNCTION fay_forward_blocks() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(b ORDER BY b.created_at DESC), '[]') FROM
        (SELECT address, created_at FROM public.forward_blocks ORDER BY created_at DESC LIMIT 1000) b
$$;
REVOKE ALL ON FUNCTION fay_forward_blocks() FROM PUBLIC;

-- The address can be asked again. Its stopped targets stay stopped.
CREATE FUNCTION fay_forward_unblock(p_address text) RETURNS boolean
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    WITH gone AS (DELETE FROM public.forward_blocks WHERE address = p_address RETURNING 1)
    SELECT EXISTS (SELECT 1 FROM gone)
$$;
REVOKE ALL ON FUNCTION fay_forward_unblock(text) FROM PUBLIC;

-- The operator allows or refuses outside targets for one account. Refusing
-- pauses those it has; allowing again resumes them.
CREATE FUNCTION fay_forward_allow(p_tenant uuid, p_allowed boolean) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE public.tenants SET forward_outside = p_allowed WHERE tenant_id = p_tenant;
    IF NOT FOUND THEN RETURN false; END IF;
    IF p_allowed THEN
        UPDATE public.forward_targets SET state = 'active', reason = NULL, updated_at = clock_timestamp()
            WHERE tenant_id = p_tenant AND to_mailbox IS NULL AND state = 'paused' AND reason = 'operator';
    ELSE
        UPDATE public.forward_targets SET state = 'paused', reason = 'operator', updated_at = clock_timestamp()
            WHERE tenant_id = p_tenant AND to_mailbox IS NULL AND state = 'active';
    END IF;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant,
        CASE WHEN p_allowed THEN 'forward.outside_on' ELSE 'forward.outside_off' END, p_tenant::text);
    RETURN true;
END $$;
REVOKE ALL ON FUNCTION fay_forward_allow(uuid, boolean) FROM PUBLIC;

CREATE FUNCTION fay_forward_notices() RETURNS TABLE(tenant_id uuid, notice_id uuid, owner_email text,
    account text, mailbox text, kind text, address text, reason text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT n.tenant_id, n.notice_id, t.owner_email, t.name, m.address, n.kind, n.address, n.reason
    FROM public.forward_notices n JOIN public.tenants t USING (tenant_id)
        JOIN public.mailboxes m USING (tenant_id, mailbox_id)
    WHERE n.noticed_at IS NULL AND t.owner_email IS NOT NULL ORDER BY n.created_at LIMIT 100
$$;
REVOKE ALL ON FUNCTION fay_forward_notices() FROM PUBLIC;

CREATE FUNCTION fay_forward_noticed(p_tenant uuid, p_notice uuid) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.forward_notices SET noticed_at = clock_timestamp()
        WHERE tenant_id = p_tenant AND notice_id = p_notice
$$;
REVOKE ALL ON FUNCTION fay_forward_noticed(uuid, uuid) FROM PUBLIC;

-- fay_claim_send as in 0017, with a choice about forwards. This release calls
-- it with true. An earlier one calls fay_claim_send(), which from here on
-- leaves forwards alone: it would send them without their content.
CREATE FUNCTION fay_claim_send(p_forwards boolean) RETURNS TABLE(tenant uuid, send uuid, lease uuid)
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
            AND (p_forwards OR q.forward_target IS NULL)
            AND (SELECT count(*) FROM public.sends b WHERE b.status='submitting' AND b.tenant_id=q.tenant_id)<2
            AND NOT EXISTS(SELECT 1 FROM public.tenants h WHERE h.tenant_id=q.tenant_id AND h.send_held_at IS NOT NULL)
            ORDER BY q.next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING s.tenant_id,s.send_id,s.lease_id;
END $$;
REVOKE ALL ON FUNCTION fay_claim_send(boolean) FROM PUBLIC;

CREATE OR REPLACE FUNCTION fay_claim_send() RETURNS TABLE(tenant uuid, send uuid, lease uuid)
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT * FROM public.fay_claim_send(false)
$$;
