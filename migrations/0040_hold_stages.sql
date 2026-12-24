-- Holds for bounces have two stages. Over the operator's limit, normal mail waits
-- and urgent sends, such as sign-in codes, go on: send_hold then has
-- "urgent_allowed": true. Over twice the limit with at least 20 bounces, and
-- for complaints, the provider's pause and the operator's hold, everything
-- waits. An earlier release holds everything in both stages.

-- As in 0017, in two stages.
CREATE OR REPLACE FUNCTION fay_hold_senders() RETURNS integer
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    s public.platform_settings;
    r record;
    over_bounces boolean;
    -- Twice the limit, with enough bounces that a few typing mistakes are not it.
    far_over boolean;
    over_complaints boolean;
    held integer := 0;
BEGIN
    SELECT * INTO STRICT s FROM public.platform_settings;
    IF s.hold_bounce_percent IS NULL AND s.hold_complaint_percent IS NULL THEN RETURN 0; END IF;
    -- Only senders with a bounce or complaint in the window can be over.
    FOR r IN SELECT t.tenant_id, t.send_held_at IS NOT NULL AS paused, x.recipients, x.bounces, x.complaints
        FROM public.tenants t, LATERAL public.fay_sending_stats(t.tenant_id, public.fay_hold_since(t)) x
        WHERE (t.send_held_at IS NULL OR t.send_hold @> '{"urgent_allowed":true}') AND t.deleting_at IS NULL AND EXISTS (SELECT 1 FROM public.send_events e
            WHERE e.tenant_id = t.tenant_id AND e.kind IN ('bounced', 'complained')
            AND e.occurred_at >= public.fay_hold_since(t))
    LOOP
        CONTINUE WHEN r.recipients < s.hold_min_recipients;
        over_bounces := s.hold_bounce_percent IS NOT NULL
            AND r.bounces * 100.0 > s.hold_bounce_percent * r.recipients;
        over_complaints := s.hold_complaint_percent IS NOT NULL AND r.complaints >= s.hold_min_complaints
            AND r.complaints * 100.0 > s.hold_complaint_percent * r.recipients;
        far_over := over_bounces AND r.bounces >= 20 AND r.bounces * 100.0 > 2 * s.hold_bounce_percent * r.recipients;
        CONTINUE WHEN NOT (over_bounces OR over_complaints);
        -- Already in the first stage, and no worse.
        CONTINUE WHEN r.paused AND NOT (far_over OR over_complaints);
        UPDATE public.tenants SET send_held_at = clock_timestamp(), send_hold_noticed_at = NULL,
            send_hold = jsonb_build_object('reason', CASE WHEN over_complaints AND NOT far_over THEN 'complaints' ELSE 'bounces' END,
                'recipients', r.recipients, 'bounces', r.bounces, 'complaints', r.complaints)
                || CASE WHEN far_over OR over_complaints THEN '{}' ELSE '{"urgent_allowed":true}' END::jsonb
        WHERE tenant_id = r.tenant_id AND (send_held_at IS NULL OR send_hold @> '{"urgent_allowed":true}');
        -- Released or held in the meantime.
        CONTINUE WHEN NOT FOUND;
        INSERT INTO public.audit_events(tenant_id, action, subject)
        VALUES (r.tenant_id, CASE WHEN far_over OR over_complaints THEN 'sending.held' ELSE 'sending.normal_held' END, format('%s of %s recipients bounced, %s complained',
            r.bounces, r.recipients, r.complaints));
        held := held + 1;
    END LOOP;
    RETURN held;
END $$;

-- As in 0018. A pause by SES also ends the first stage's exception.
CREATE OR REPLACE FUNCTION fay_ses_status(p_tenant uuid, p_status text, p_cause text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    held boolean := false;
BEGIN
    UPDATE public.tenants SET ses_status = p_status, ses_checked_at = clock_timestamp() WHERE tenant_id = p_tenant;
    IF p_status = 'DISABLED' THEN
        UPDATE public.tenants SET send_held_at = clock_timestamp(), send_hold_noticed_at = NULL,
            send_hold = jsonb_build_object('reason', 'provider', 'cause', left(p_cause, 200))
        WHERE tenant_id = p_tenant AND (send_held_at IS NULL OR send_hold @> '{"urgent_allowed":true}');
        held := FOUND;
        IF held THEN
            INSERT INTO public.audit_events(tenant_id, action, subject)
            VALUES (p_tenant, 'sending.held', 'Amazon SES paused sending: ' || coalesce(left(p_cause, 200), 'no cause given'));
        END IF;
    ELSE
        UPDATE public.tenants SET send_held_at = NULL, send_hold = NULL, send_hold_noticed_at = NULL,
            send_released_at = clock_timestamp()
        WHERE tenant_id = p_tenant AND send_hold->>'reason' = 'provider';
    END IF;
    RETURN held;
END $$;

-- As in 0019. The operator can turn the first stage into a full hold.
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
            IF t.send_held_at IS NULL OR t.send_hold @> '{"urgent_allowed":true}' THEN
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

-- As in 0039, letting urgent sends through in the first stage.
CREATE OR REPLACE FUNCTION fay_claim_next(p_slots integer, p_room bigint, p_small bigint)
RETURNS TABLE(tenant uuid, send uuid, lease uuid, size bigint)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    most bigint;
    pick record;
BEGIN
    -- One claim at a time, or two workers could take the same last slot.
    PERFORM pg_advisory_xact_lock(hashtextextended('fay claim send', 0));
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
    FOREACH most IN ARRAY ARRAY[9223372036854775807, p_small] LOOP
        SELECT t.tenant_id, q.send_id, q.bytes INTO pick FROM public.tenants t
        CROSS JOIN LATERAL (SELECT count(*) AS busy, count(*) FILTER (WHERE NOT b.urgent) AS normal
            FROM public.sends b WHERE b.status='submitting' AND b.tenant_id=t.tenant_id) r
        CROSS JOIN LATERAL (SELECT w.send_id, w.urgent, w.next_attempt_at, z.bytes FROM public.sends w
            CROSS JOIN LATERAL (SELECT CASE WHEN w.size_bytes>0 THEN w.size_bytes
                WHEN w.forward_target IS NOT NULL THEN 20971520 ELSE w.attachment_bytes END::bigint AS bytes) z
            WHERE w.tenant_id=t.tenant_id AND w.status='queued' AND w.next_attempt_at<=clock_timestamp()
            AND w.urgent>=(p_slots>2 AND r.normal>=p_slots-1) AND z.bytes<=most
            ORDER BY w.urgent DESC, w.next_attempt_at LIMIT 1) q
        WHERE r.busy<p_slots AND (t.send_held_at IS NULL OR (q.urgent AND t.send_hold @> '{"urgent_allowed":true}'))
        ORDER BY r.busy, q.urgent DESC, q.next_attempt_at LIMIT 1;
        IF NOT FOUND THEN RETURN; END IF;
        EXIT WHEN pick.bytes<=greatest(p_room, p_small);
    END LOOP;
    -- It may have been cancelled a moment ago.
    RETURN QUERY UPDATE public.sends s SET status='submitting',attempts=s.attempts+1,data_at=NULL,
        lease_id=gen_random_uuid(),lease_expires_at=clock_timestamp()+interval '10 minutes',
        updated_at=clock_timestamp()
        WHERE s.tenant_id=pick.tenant_id AND s.send_id=pick.send_id AND s.status='queued'
        RETURNING s.tenant_id,s.send_id,s.lease_id,pick.bytes;
END $$;

-- Sends give up 24 hours after they were due. The time their account was held
-- does not count, whichever way the hold ends or changes.
CREATE FUNCTION fay_extend_held() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE public.sends SET expires_at = expires_at
        + greatest(interval '0', clock_timestamp() - greatest(OLD.send_held_at, created_at, send_at))
        WHERE tenant_id = NEW.tenant_id AND status = 'queued';
    RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION fay_extend_held() FROM PUBLIC;
CREATE TRIGGER extend_held AFTER UPDATE OF send_held_at ON tenants FOR EACH ROW
    WHEN (OLD.send_held_at IS NOT NULL AND NEW.send_held_at IS DISTINCT FROM OLD.send_held_at)
    EXECUTE FUNCTION fay_extend_held();

-- Hard bounces of all mail through the operator's own provider in 7 days, when
-- they pass the operator's limit. A provider judges the whole account, and a
-- release does not reset what it counted. One row, or none.
CREATE FUNCTION fay_service_bounces() RETURNS TABLE(recipients bigint, bounces bigint, alert_email text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT x.recipients, x.bounces, s.alert_email FROM public.platform_settings s,
        LATERAL (SELECT coalesce(sum(y.recipients), 0)::bigint AS recipients, coalesce(sum(y.bounces), 0)::bigint AS bounces
            FROM public.tenants t, LATERAL public.fay_sending_stats(t.tenant_id, clock_timestamp() - interval '7 days') y
            WHERE NOT EXISTS (SELECT 1 FROM public.relay_settings r WHERE r.tenant_id = t.tenant_id)) x
    WHERE s.hold_bounce_percent IS NOT NULL AND s.alert_email IS NOT NULL
        AND EXISTS (SELECT 1 FROM public.platform_relay) AND x.recipients >= s.hold_min_recipients
        AND x.bounces * 100.0 > s.hold_bounce_percent * x.recipients
$$;
REVOKE ALL ON FUNCTION fay_service_bounces() FROM PUBLIC;
