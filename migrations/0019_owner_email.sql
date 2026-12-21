-- The operator can change an account's owner email from the console.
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
    -- Sign-in links go to this address. The API checks its form; the unique
    -- index refuses one that another account already uses.
    IF changes ? 'owner_email' THEN t.owner_email := lower(changes->>'owner_email'); END IF;
    UPDATE public.tenants SET plan = t.plan, trial_ends_at = t.trial_ends_at, quota_bytes = t.quota_bytes,
        daily_recipients = t.daily_recipients, monthly_recipients = t.monthly_recipients,
        max_mailboxes = t.max_mailboxes, max_domains = t.max_domains, max_send_only = t.max_send_only,
        suspended_at = t.suspended_at, paused_at = t.paused_at, paused_until = t.paused_until,
        trial_notice = t.trial_notice, pause_notice = t.pause_notice, pause_noticed_at = t.pause_noticed_at,
        delete_after = t.delete_after, send_held_at = t.send_held_at, send_hold = t.send_hold,
        send_hold_noticed_at = t.send_hold_noticed_at, send_released_at = t.send_released_at,
        ramp_lifted = t.ramp_lifted, owner_email = t.owner_email WHERE tenant_id = p_tenant;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant, 'platform.updated', changes::text);
    RETURN (SELECT x FROM jsonb_array_elements(public.fay_platform_tenants()) x WHERE x->>'tenant_id' = p_tenant::text);
END $$;
