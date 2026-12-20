-- Paused accounts: a trial that ends without a free plan pauses the account
-- instead of suspending it. The owner can still sign in, read mail until
-- paused_until and upgrade. Nothing is deleted.
ALTER TABLE tenants
    ADD COLUMN paused_at timestamptz,
    ADD COLUMN paused_until timestamptz,
    -- The last notice emailed about the trial: 1 a week before, 2 a day before, 3 paused.
    ADD COLUMN trial_notice smallint NOT NULL DEFAULT 0 CHECK (trial_notice BETWEEN 0 AND 3);
ALTER TABLE platform_settings
    ADD COLUMN pause_grace_days integer NOT NULL DEFAULT 30 CHECK (pause_grace_days BETWEEN 0 AND 365),
    ADD COLUMN upgrade_url text CHECK (length(upgrade_url) <= 500);

-- Owners who are due a notice about their trial. Only when trials end in a pause.
CREATE FUNCTION fay_trial_notices() RETURNS TABLE(tenant_id uuid, owner_email text, name text,
    trial_ends_at timestamptz, paused_at timestamptz, paused_until timestamptz, level smallint)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT t.tenant_id, t.owner_email, t.name, t.trial_ends_at, t.paused_at, t.paused_until,
        CASE WHEN t.paused_at IS NOT NULL THEN 3
            WHEN t.trial_ends_at <= clock_timestamp() + interval '1 day' THEN 2 ELSE 1 END::smallint
    FROM public.tenants t, public.platform_settings s
    WHERE t.owner_email IS NOT NULL AND t.suspended_at IS NULL AND (
        (t.paused_at IS NOT NULL AND t.trial_notice < 3)
        OR (t.paused_at IS NULL AND t.plan = 'trial' AND NOT s.free_enabled AND t.trial_ends_at > clock_timestamp()
            AND ((t.trial_ends_at <= clock_timestamp() + interval '1 day' AND t.trial_notice < 2)
                OR (t.trial_ends_at <= clock_timestamp() + interval '7 days' AND t.trial_notice < 1))))
    ORDER BY t.tenant_id LIMIT 100
$$;

CREATE FUNCTION fay_trial_noticed(p_tenant uuid, p_level smallint) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.tenants SET trial_notice = greatest(trial_notice, p_level) WHERE tenant_id = p_tenant
$$;

-- As in 0014, plus the grace period and the upgrade link.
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
        free_monthly_recipients, send_only_addresses, pause_grace_days, upgrade_url, updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.plans, cur.plans_note,
        cur.legal_links, cur.trial_monthly_recipients, cur.free_monthly_recipients,
        cur.send_only_addresses, cur.pause_grace_days, cur.upgrade_url, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

-- As in 0014, plus the pause.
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
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id AND m.receives) AS mailboxes,
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id AND NOT m.receives) AS send_only,
            (SELECT count(*) FROM public.domains d WHERE d.tenant_id = t.tenant_id) AS domains
        FROM public.tenants t) t
$$;

-- As in 0014. A new plan, a longer trial or paused=false ends a pause.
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
    UPDATE public.tenants SET plan = t.plan, trial_ends_at = t.trial_ends_at, quota_bytes = t.quota_bytes,
        daily_recipients = t.daily_recipients, monthly_recipients = t.monthly_recipients,
        max_mailboxes = t.max_mailboxes, max_domains = t.max_domains, max_send_only = t.max_send_only,
        suspended_at = t.suspended_at, paused_at = t.paused_at, paused_until = t.paused_until,
        trial_notice = t.trial_notice WHERE tenant_id = p_tenant;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant, 'platform.updated', changes::text);
    RETURN (SELECT x FROM jsonb_array_elements(public.fay_platform_tenants()) x WHERE x->>'tenant_id' = p_tenant::text);
END $$;

REVOKE ALL ON FUNCTION fay_trial_notices() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_trial_noticed(uuid, smallint) FROM PUBLIC;
