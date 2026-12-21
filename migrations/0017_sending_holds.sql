-- Sending holds and a ramp for new accounts. Both stay off until the operator
-- sets them. A hold stops sending only: mail keeps arriving and can be read.
ALTER TABLE platform_settings
    -- Hard bounces and spam complaints, as a share of recipients over the last
    -- 7 days, above which sending is held. NULL turns that check off.
    ADD COLUMN hold_bounce_percent numeric(5,2) CHECK (hold_bounce_percent > 0 AND hold_bounce_percent <= 100),
    ADD COLUMN hold_complaint_percent numeric(6,3) CHECK (hold_complaint_percent > 0 AND hold_complaint_percent <= 100),
    -- Too few sends say nothing about a sender.
    ADD COLUMN hold_min_recipients integer NOT NULL DEFAULT 50 CHECK (hold_min_recipients BETWEEN 1 AND 1000000),
    ADD COLUMN hold_min_complaints integer NOT NULL DEFAULT 2 CHECK (hold_min_complaints BETWEEN 1 AND 1000),
    -- For this many days after an account is created its daily limit starts at
    -- ramp_daily_recipients and doubles every week. NULL turns the ramp off.
    ADD COLUMN ramp_days integer CHECK (ramp_days BETWEEN 1 AND 365),
    ADD COLUMN ramp_daily_recipients integer NOT NULL DEFAULT 100 CHECK (ramp_daily_recipients BETWEEN 1 AND 1000000),
    -- Where the operator is told about automatic holds.
    ADD COLUMN alert_email text CHECK (length(alert_email) <= 320 AND alert_email ~ '^[^@\s]+@[^@\s]+$');
ALTER TABLE tenants
    ADD COLUMN send_held_at timestamptz,
    -- Why: {"reason":"bounces"|"complaints"|"operator", and for automatic holds
    -- "recipients","bounces","complaints"}.
    ADD COLUMN send_hold jsonb,
    -- The owner, and for automatic holds the operator, have been told.
    ADD COLUMN send_hold_noticed_at timestamptz,
    -- Rates are measured after the last release, so old bounces cannot hold again.
    ADD COLUMN send_released_at timestamptz,
    ADD COLUMN ramp_lifted boolean NOT NULL DEFAULT false,
    ADD CHECK ((send_held_at IS NULL) = (send_hold IS NULL));

CREATE INDEX sends_recent ON sends(tenant_id, created_at);

-- Recipients sent since p_since, and how many of them hard-bounced or complained.
CREATE FUNCTION fay_sending_stats(p_tenant uuid, p_since timestamptz)
RETURNS TABLE(recipients bigint, bounces bigint, complaints bigint)
LANGUAGE sql STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT
        (SELECT coalesce(sum(cardinality(s.recipients) + cardinality(s.bcc)), 0)::bigint FROM public.sends s
            WHERE s.tenant_id = p_tenant AND s.created_at >= p_since AND s.status IN ('accepted', 'unknown')),
        (SELECT count(DISTINCT (e.send_id, e.recipient)) FROM public.send_events e
            JOIN public.sends s ON s.tenant_id = e.tenant_id AND s.send_id = e.send_id
            WHERE e.tenant_id = p_tenant AND s.created_at >= p_since
            AND e.kind = 'bounced' AND e.reason->>'type' = 'permanent'),
        (SELECT count(DISTINCT (e.send_id, e.recipient)) FROM public.send_events e
            JOIN public.sends s ON s.tenant_id = e.tenant_id AND s.send_id = e.send_id
            WHERE e.tenant_id = p_tenant AND s.created_at >= p_since
            AND e.kind = 'complained' AND coalesce(e.reason->>'type', '') <> 'not-spam')
$$;

-- The start of the window that holds are measured over.
CREATE FUNCTION fay_hold_since(t public.tenants) RETURNS timestamptz
LANGUAGE sql STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT greatest(clock_timestamp() - interval '7 days', coalesce(t.send_released_at, '-infinity'))
$$;

-- The daily recipient limit, lowered while a new account ramps up.
CREATE FUNCTION fay_daily_limit(p_tenant uuid) RETURNS integer
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT CASE WHEN s.ramp_days IS NULL OR t.ramp_lifted
            OR t.created_at <= clock_timestamp() - s.ramp_days * interval '1 day' THEN t.daily_recipients
        ELSE least(t.daily_recipients::numeric, s.ramp_daily_recipients
            * power(2::numeric, floor(extract(epoch FROM clock_timestamp() - t.created_at) / 604800)))::integer
        END
    FROM public.tenants t LEFT JOIN public.platform_settings s ON true WHERE t.tenant_id = p_tenant
$$;

-- Holds every sender over a limit. Returns how many were held.
CREATE FUNCTION fay_hold_senders() RETURNS integer
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    s public.platform_settings;
    r record;
    over_bounces boolean;
    over_complaints boolean;
    held integer := 0;
BEGIN
    SELECT * INTO STRICT s FROM public.platform_settings;
    IF s.hold_bounce_percent IS NULL AND s.hold_complaint_percent IS NULL THEN RETURN 0; END IF;
    -- Only senders with a bounce or complaint in the window can be over.
    FOR r IN SELECT t.tenant_id, x.recipients, x.bounces, x.complaints
        FROM public.tenants t, LATERAL public.fay_sending_stats(t.tenant_id, public.fay_hold_since(t)) x
        WHERE t.send_held_at IS NULL AND t.deleting_at IS NULL AND EXISTS (SELECT 1 FROM public.send_events e
            WHERE e.tenant_id = t.tenant_id AND e.kind IN ('bounced', 'complained')
            AND e.occurred_at >= public.fay_hold_since(t))
    LOOP
        CONTINUE WHEN r.recipients < s.hold_min_recipients;
        over_bounces := s.hold_bounce_percent IS NOT NULL
            AND r.bounces * 100.0 > s.hold_bounce_percent * r.recipients;
        over_complaints := s.hold_complaint_percent IS NOT NULL AND r.complaints >= s.hold_min_complaints
            AND r.complaints * 100.0 > s.hold_complaint_percent * r.recipients;
        CONTINUE WHEN NOT (over_bounces OR over_complaints);
        UPDATE public.tenants SET send_held_at = clock_timestamp(), send_hold_noticed_at = NULL,
            send_hold = jsonb_build_object('reason', CASE WHEN over_bounces THEN 'bounces' ELSE 'complaints' END,
                'recipients', r.recipients, 'bounces', r.bounces, 'complaints', r.complaints)
        WHERE tenant_id = r.tenant_id AND send_held_at IS NULL;
        INSERT INTO public.audit_events(tenant_id, action, subject)
        VALUES (r.tenant_id, 'sending.held', format('%s of %s recipients bounced, %s complained',
            r.bounces, r.recipients, r.complaints));
        held := held + 1;
    END LOOP;
    RETURN held;
END $$;

-- Held senders whose owner and operator have not been told yet.
CREATE FUNCTION fay_hold_notices() RETURNS TABLE(tenant_id uuid, owner_email text, name text,
    held_at timestamptz, hold jsonb, alert_email text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT t.tenant_id, t.owner_email, t.name, t.send_held_at, t.send_hold, s.alert_email
    FROM public.tenants t, public.platform_settings s
    WHERE t.send_held_at IS NOT NULL AND t.send_hold_noticed_at IS NULL
    ORDER BY t.send_held_at LIMIT 100
$$;

-- Matching the hold time keeps a release and a new hold from being marked by an old notice.
CREATE FUNCTION fay_hold_noticed(p_tenant uuid, p_held timestamptz) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.tenants SET send_hold_noticed_at = clock_timestamp()
    WHERE tenant_id = p_tenant AND send_held_at = p_held
$$;

-- As in 0003. Held senders keep their queue until they are released.
CREATE OR REPLACE FUNCTION fay_claim_send() RETURNS TABLE(tenant uuid,send uuid,lease uuid)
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
            AND NOT EXISTS(SELECT 1 FROM public.tenants h WHERE h.tenant_id=q.tenant_id AND h.send_held_at IS NOT NULL)
            ORDER BY q.next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING s.tenant_id,s.send_id,s.lease_id;
END $$;

-- As in 0016, plus the hold and ramp settings.
CREATE OR REPLACE FUNCTION fay_platform_configure(changes jsonb) RETURNS jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    cur public.platform_settings;
BEGIN
    SELECT * INTO STRICT cur FROM public.platform_settings FOR UPDATE;
    cur := jsonb_populate_record(cur, changes - 'singleton' - 'updated_at');
    cur.updated_at := clock_timestamp();
    UPDATE public.platform_settings SET (signups_open, trial_days, trial_quota_bytes, trial_daily_recipients,
        trial_mailboxes, trial_domains, free_enabled, free_quota_bytes, free_daily_recipients,
        free_mailboxes, free_domains, plans, plans_note, legal_links, trial_monthly_recipients,
        free_monthly_recipients, send_only_addresses, pause_grace_days, upgrade_url, delete_paused_days,
        hold_bounce_percent, hold_complaint_percent, hold_min_recipients, hold_min_complaints,
        ramp_days, ramp_daily_recipients, alert_email,
        updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.plans, cur.plans_note,
        cur.legal_links, cur.trial_monthly_recipients, cur.free_monthly_recipients,
        cur.send_only_addresses, cur.pause_grace_days, cur.upgrade_url, cur.delete_paused_days,
        cur.hold_bounce_percent, cur.hold_complaint_percent, cur.hold_min_recipients, cur.hold_min_complaints,
        cur.ramp_days, cur.ramp_daily_recipients, cur.alert_email, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

-- As in 0016, plus holds, the ramp and the last 7 days of sending.
CREATE OR REPLACE FUNCTION fay_platform_tenants() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(t ORDER BY t.created_at DESC), '[]') FROM (
        SELECT t.tenant_id, t.name, t.owner_email, t.plan, t.trial_ends_at, t.suspended_at,
            t.quota_bytes, t.used_bytes, t.daily_recipients, t.max_mailboxes, t.max_domains, t.created_at,
            CASE WHEN t.sent_on = (clock_timestamp() AT TIME ZONE 'UTC')::date THEN t.sent_recipients ELSE 0 END AS sent_today,
            t.monthly_recipients,
            CASE WHEN t.sent_month = date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date
                THEN t.month_recipients ELSE 0 END AS sent_this_month,
            t.max_send_only, t.paused_at, t.paused_until,
            CASE WHEN t.deleting_at IS NOT NULL THEN t.deleting_at
                WHEN public.fay_deletable(t, s) THEN coalesce(t.delete_after, t.paused_at + s.delete_paused_days * interval '1 day')
            END AS deletes_at,
            t.send_held_at, t.send_hold, t.ramp_lifted, public.fay_daily_limit(t.tenant_id) AS daily_limit,
            (SELECT to_jsonb(x) FROM public.fay_sending_stats(t.tenant_id, public.fay_hold_since(t)) x) AS sending,
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id AND m.receives) AS mailboxes,
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id AND NOT m.receives) AS send_only,
            (SELECT count(*) FROM public.domains d WHERE d.tenant_id = t.tenant_id) AS domains
        FROM public.tenants t, public.platform_settings s) t
$$;

-- As in 0016, plus holding or releasing sending and lifting the ramp.
CREATE OR REPLACE FUNCTION fay_platform_update(p_tenant uuid, changes jsonb) RETURNS jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    s public.platform_settings;
    t public.tenants;
    next_plan text;
BEGIN
    SELECT * INTO STRICT s FROM public.platform_settings;
    SELECT * INTO t FROM public.tenants WHERE tenant_id = p_tenant FOR UPDATE;
    IF NOT FOUND THEN RETURN NULL; END IF;
    IF t.deleting_at IS NOT NULL THEN
        RAISE EXCEPTION 'account is being deleted' USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    next_plan := coalesce(changes->>'plan', t.plan);
    IF next_plan IS DISTINCT FROM t.plan THEN
        t.plan := next_plan;
        t.trial_ends_at := CASE WHEN next_plan = 'trial'
            THEN clock_timestamp() + greatest(s.trial_days, 1) * interval '1 day' END;
        IF next_plan = 'trial' THEN
            t.quota_bytes := s.trial_quota_bytes; t.daily_recipients := s.trial_daily_recipients;
            t.max_mailboxes := s.trial_mailboxes; t.max_domains := s.trial_domains;
            t.monthly_recipients := s.trial_monthly_recipients;
        ELSIF next_plan = 'free' THEN
            t.quota_bytes := s.free_quota_bytes; t.daily_recipients := s.free_daily_recipients;
            t.max_mailboxes := s.free_mailboxes; t.max_domains := s.free_domains;
            t.monthly_recipients := s.free_monthly_recipients;
        END IF;
        IF next_plan IN ('trial', 'free') THEN t.max_send_only := s.send_only_addresses; END IF;
        -- A new plan ends a pause.
        t.paused_at := NULL; t.paused_until := NULL; t.trial_notice := 0;
    END IF;
    IF changes ? 'trial_ends_at' THEN
        IF t.plan <> 'trial' THEN RAISE EXCEPTION 'not on trial' USING ERRCODE = 'check_violation'; END IF;
        t.trial_ends_at := (changes->>'trial_ends_at')::timestamptz;
        t.trial_notice := 0;
        -- A longer trial ends a pause.
        IF t.trial_ends_at > clock_timestamp() THEN t.paused_at := NULL; t.paused_until := NULL; END IF;
    END IF;
    IF changes ? 'quota_bytes' THEN t.quota_bytes := (changes->>'quota_bytes')::bigint; END IF;
    IF changes ? 'daily_recipients' THEN t.daily_recipients := (changes->>'daily_recipients')::integer; END IF;
    IF changes ? 'monthly_recipients' THEN t.monthly_recipients := (changes->>'monthly_recipients')::integer; END IF;
    IF changes ? 'max_mailboxes' THEN t.max_mailboxes := (changes->>'max_mailboxes')::integer; END IF;
    IF changes ? 'max_send_only' THEN t.max_send_only := (changes->>'max_send_only')::integer; END IF;
    IF changes ? 'max_domains' THEN t.max_domains := (changes->>'max_domains')::integer; END IF;
    IF changes ? 'suspended' THEN
        t.suspended_at := CASE WHEN (changes->>'suspended')::boolean
            THEN coalesce(t.suspended_at, clock_timestamp()) END;
    END IF;
    IF changes ? 'paused' THEN
        IF (changes->>'paused')::boolean THEN
            t.paused_at := coalesce(t.paused_at, clock_timestamp());
            t.paused_until := coalesce(t.paused_until, clock_timestamp() + s.pause_grace_days * interval '1 day');
        ELSIF t.plan = 'trial' AND t.trial_ends_at <= clock_timestamp() THEN
            RAISE EXCEPTION 'trial has ended' USING ERRCODE = 'check_violation';
        ELSE
            t.paused_at := NULL; t.paused_until := NULL;
        END IF;
    END IF;
    -- Whatever ended the pause also cancels its notices and any deletion.
    IF t.paused_at IS NULL THEN
        t.pause_notice := 0; t.pause_noticed_at := NULL; t.delete_after := NULL;
    END IF;
    IF changes ? 'send_held' THEN
        IF (changes->>'send_held')::boolean THEN
            IF t.send_held_at IS NULL THEN
                t.send_held_at := clock_timestamp(); t.send_hold := '{"reason":"operator"}';
                t.send_hold_noticed_at := NULL;
            END IF;
        ELSIF t.send_held_at IS NOT NULL THEN
            -- Rates start again from here, so the same bounces cannot hold twice.
            t.send_held_at := NULL; t.send_hold := NULL; t.send_hold_noticed_at := NULL;
            t.send_released_at := clock_timestamp();
        END IF;
    END IF;
    IF changes ? 'ramp_lifted' THEN t.ramp_lifted := (changes->>'ramp_lifted')::boolean; END IF;
    UPDATE public.tenants SET plan = t.plan, trial_ends_at = t.trial_ends_at, quota_bytes = t.quota_bytes,
        daily_recipients = t.daily_recipients, monthly_recipients = t.monthly_recipients,
        max_mailboxes = t.max_mailboxes, max_domains = t.max_domains, max_send_only = t.max_send_only,
        suspended_at = t.suspended_at, paused_at = t.paused_at, paused_until = t.paused_until,
        trial_notice = t.trial_notice, pause_notice = t.pause_notice, pause_noticed_at = t.pause_noticed_at,
        delete_after = t.delete_after, send_held_at = t.send_held_at, send_hold = t.send_hold,
        send_hold_noticed_at = t.send_hold_noticed_at, send_released_at = t.send_released_at,
        ramp_lifted = t.ramp_lifted WHERE tenant_id = p_tenant;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant, 'platform.updated', changes::text);
    RETURN (SELECT x FROM jsonb_array_elements(public.fay_platform_tenants()) x WHERE x->>'tenant_id' = p_tenant::text);
END $$;

REVOKE ALL ON FUNCTION fay_sending_stats(uuid, timestamptz) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_hold_since(public.tenants) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_daily_limit(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_hold_senders() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_hold_notices() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_hold_noticed(uuid, timestamptz) FROM PUBLIC;
