-- Deleting unpaid paused accounts, when the operator turns it on. Owners are
-- told before mail-app sign-in stops, and 30, 7 and 1 day before deletion.
-- Paying, a later trial end or ending the pause cancels everything here.
ALTER TABLE platform_settings
    -- NULL keeps paused accounts forever.
    ADD COLUMN delete_paused_days integer CHECK (delete_paused_days BETWEEN 31 AND 3650);
ALTER TABLE tenants
    -- The last notice about the pause: 1 reading ends soon, 2 deletion in 30 days, 3 in 7, 4 in 1.
    ADD COLUMN pause_notice smallint NOT NULL DEFAULT 0 CHECK (pause_notice BETWEEN 0 AND 4),
    ADD COLUMN pause_noticed_at timestamptz,
    -- Fixed by the first warning, so a later setting change cannot shorten the notice.
    ADD COLUMN delete_after timestamptz,
    -- Set when deletion has started. The account then only waits to be removed.
    ADD COLUMN deleting_at timestamptz;

-- What is left of a deleted account until the owner has been told.
CREATE TABLE deleted_tenants (
    tenant_id uuid PRIMARY KEY,
    owner_email text,
    name text NOT NULL,
    deleted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    notified_at timestamptz
);
ALTER TABLE deleted_tenants ENABLE ROW LEVEL SECURITY;

-- Paused trials that deletion applies to.
CREATE FUNCTION fay_deletable(t public.tenants, s public.platform_settings) RETURNS boolean
LANGUAGE sql IMMUTABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT t.paused_at IS NOT NULL AND t.plan = 'trial' AND t.suspended_at IS NULL
        AND t.deleting_at IS NULL AND s.delete_paused_days IS NOT NULL
$$;

-- Owners due a notice about their pause. `deletes_at` is the deletion time the
-- notice states; for the first warning it becomes delete_after.
CREATE FUNCTION fay_pause_notices() RETURNS TABLE(tenant_id uuid, owner_email text, name text,
    paused_at timestamptz, paused_until timestamptz, deletes_at timestamptz, level smallint)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT tenant_id, owner_email, name, paused_at, paused_until, deletes_at, level FROM (
        SELECT t.tenant_id, t.owner_email, t.name, t.paused_at, t.paused_until,
            coalesce(t.delete_after, greatest(t.paused_at + s.delete_paused_days * interval '1 day',
                clock_timestamp() + interval '30 days')) AS deletes_at,
            CASE
                WHEN public.fay_deletable(t, s) AND t.pause_notice < 4 AND t.pause_notice >= 3
                    AND t.delete_after <= clock_timestamp() + interval '1 day' THEN 4
                WHEN public.fay_deletable(t, s) AND t.pause_notice < 3 AND t.pause_notice >= 2
                    AND t.delete_after <= clock_timestamp() + interval '7 days' THEN 3
                WHEN public.fay_deletable(t, s) AND t.pause_notice < 2 AND t.trial_notice >= 3
                    AND t.paused_at + s.delete_paused_days * interval '1 day' <= clock_timestamp() + interval '30 days' THEN 2
                -- Only when the grace is long enough for a separate warning.
                WHEN t.paused_at IS NOT NULL AND t.suspended_at IS NULL AND t.pause_notice < 1 AND t.trial_notice >= 3
                    AND t.paused_until > clock_timestamp() AND t.paused_until <= clock_timestamp() + interval '7 days'
                    AND t.paused_until - t.paused_at > interval '7 days' THEN 1
            END::smallint AS level
        FROM public.tenants t, public.platform_settings s
        WHERE t.owner_email IS NOT NULL) due
    WHERE level IS NOT NULL ORDER BY tenant_id LIMIT 100
$$;

-- Records a sent notice. The first deletion warning fixes the deletion time.
CREATE FUNCTION fay_pause_noticed(p_tenant uuid, p_level smallint, p_deletes timestamptz) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.tenants SET pause_notice = greatest(pause_notice, p_level),
        pause_noticed_at = clock_timestamp(),
        delete_after = CASE WHEN p_level >= 2 THEN coalesce(delete_after, p_deletes) ELSE delete_after END
    WHERE tenant_id = p_tenant AND paused_at IS NOT NULL
$$;

CREATE FUNCTION fay_deleted_notices() RETURNS TABLE(tenant_id uuid, owner_email text, name text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT tenant_id, owner_email, name FROM public.deleted_tenants
    WHERE notified_at IS NULL AND owner_email IS NOT NULL ORDER BY deleted_at LIMIT 100
$$;

-- After the last email the address is forgotten too.
CREATE FUNCTION fay_deleted_noticed(p_tenant uuid) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.deleted_tenants SET notified_at = clock_timestamp(), owner_email = NULL WHERE tenant_id = p_tenant
$$;

-- As in 0015, plus the deletion setting.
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
        updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.plans, cur.plans_note,
        cur.legal_links, cur.trial_monthly_recipients, cur.free_monthly_recipients,
        cur.send_only_addresses, cur.pause_grace_days, cur.upgrade_url, cur.delete_paused_days, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

-- As in 0015, plus the deletion time.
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
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id AND m.receives) AS mailboxes,
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id AND NOT m.receives) AS send_only,
            (SELECT count(*) FROM public.domains d WHERE d.tenant_id = t.tenant_id) AS domains
        FROM public.tenants t, public.platform_settings s) t
$$;

-- As in 0015. Ending a pause also cancels deletion. An account being deleted
-- cannot be changed.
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
    UPDATE public.tenants SET plan = t.plan, trial_ends_at = t.trial_ends_at, quota_bytes = t.quota_bytes,
        daily_recipients = t.daily_recipients, monthly_recipients = t.monthly_recipients,
        max_mailboxes = t.max_mailboxes, max_domains = t.max_domains, max_send_only = t.max_send_only,
        suspended_at = t.suspended_at, paused_at = t.paused_at, paused_until = t.paused_until,
        trial_notice = t.trial_notice, pause_notice = t.pause_notice, pause_noticed_at = t.pause_noticed_at,
        delete_after = t.delete_after WHERE tenant_id = p_tenant;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant, 'platform.updated', changes::text);
    RETURN (SELECT x FROM jsonb_array_elements(public.fay_platform_tenants()) x WHERE x->>'tenant_id' = p_tenant::text);
END $$;

REVOKE ALL ON FUNCTION fay_pause_notices() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_pause_noticed(uuid, smallint, timestamptz) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_deleted_notices() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_deleted_noticed(uuid) FROM PUBLIC;
