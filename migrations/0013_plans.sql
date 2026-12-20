-- Plans shown on the product page, links to the operator's legal pages and a
-- monthly sending limit. FayMail never charges: plan cards are display text.

ALTER TABLE platform_settings
    ADD COLUMN plans jsonb NOT NULL DEFAULT '[]'
        CHECK (jsonb_typeof(plans) = 'array' AND jsonb_array_length(plans) <= 4),
    ADD COLUMN plans_note text CHECK (length(plans_note) <= 300),
    ADD COLUMN legal_links jsonb NOT NULL DEFAULT '[]'
        CHECK (jsonb_typeof(legal_links) = 'array' AND jsonb_array_length(legal_links) <= 8),
    ADD COLUMN trial_monthly_recipients integer CHECK (trial_monthly_recipients >= 0),
    ADD COLUMN free_monthly_recipients integer CHECK (free_monthly_recipients >= 0);

-- No limit when empty. The counter belongs to the calendar month in UTC.
ALTER TABLE tenants
    ADD COLUMN monthly_recipients integer CHECK (monthly_recipients >= 0),
    ADD COLUMN sent_month date,
    ADD COLUMN month_recipients integer NOT NULL DEFAULT 0 CHECK (month_recipients >= 0);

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
        free_monthly_recipients, updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.plans, cur.plans_note,
        cur.legal_links, cur.trial_monthly_recipients, cur.free_monthly_recipients, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

CREATE OR REPLACE FUNCTION fay_platform_tenants() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(t ORDER BY t.created_at DESC), '[]') FROM (
        SELECT t.tenant_id, t.name, t.owner_email, t.plan, t.trial_ends_at, t.suspended_at,
            t.quota_bytes, t.used_bytes, t.daily_recipients, t.max_mailboxes, t.max_domains, t.created_at,
            CASE WHEN t.sent_on = (clock_timestamp() AT TIME ZONE 'UTC')::date THEN t.sent_recipients ELSE 0 END AS sent_today,
            t.monthly_recipients,
            CASE WHEN t.sent_month = date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date
                THEN t.month_recipients ELSE 0 END AS sent_this_month,
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id) AS mailboxes,
            (SELECT count(*) FROM public.domains d WHERE d.tenant_id = t.tenant_id) AS domains
        FROM public.tenants t) t
$$;

-- As in 0010, plus monthly_recipients. Null removes the monthly limit.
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
    END IF;
    IF changes ? 'trial_ends_at' THEN
        IF t.plan <> 'trial' THEN RAISE EXCEPTION 'not on trial' USING ERRCODE = 'check_violation'; END IF;
        t.trial_ends_at := (changes->>'trial_ends_at')::timestamptz;
    END IF;
    IF changes ? 'quota_bytes' THEN t.quota_bytes := (changes->>'quota_bytes')::bigint; END IF;
    IF changes ? 'daily_recipients' THEN t.daily_recipients := (changes->>'daily_recipients')::integer; END IF;
    IF changes ? 'monthly_recipients' THEN t.monthly_recipients := (changes->>'monthly_recipients')::integer; END IF;
    IF changes ? 'max_mailboxes' THEN t.max_mailboxes := (changes->>'max_mailboxes')::integer; END IF;
    IF changes ? 'max_domains' THEN t.max_domains := (changes->>'max_domains')::integer; END IF;
    IF changes ? 'suspended' THEN
        t.suspended_at := CASE WHEN (changes->>'suspended')::boolean
            THEN coalesce(t.suspended_at, clock_timestamp()) END;
    END IF;
    UPDATE public.tenants SET plan = t.plan, trial_ends_at = t.trial_ends_at, quota_bytes = t.quota_bytes,
        daily_recipients = t.daily_recipients, monthly_recipients = t.monthly_recipients,
        max_mailboxes = t.max_mailboxes, max_domains = t.max_domains,
        suspended_at = t.suspended_at WHERE tenant_id = p_tenant;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant, 'platform.updated', changes::text);
    RETURN (SELECT x FROM jsonb_array_elements(public.fay_platform_tenants()) x WHERE x->>'tenant_id' = p_tenant::text);
END $$;

-- As in 0010, plus the monthly limit of the allowance.
CREATE OR REPLACE FUNCTION fay_sign_up(p_token bytea, p_tenant uuid, p_name text) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    s public.platform_settings;
    address text;
BEGIN
    SELECT * INTO STRICT s FROM public.platform_settings;
    UPDATE public.email_tokens SET used_at = clock_timestamp()
        WHERE digest = p_token AND purpose = 'signup' AND used_at IS NULL AND expires_at > clock_timestamp()
        RETURNING email INTO address;
    IF address IS NULL OR NOT s.signups_open OR EXISTS(SELECT 1 FROM public.tenants WHERE owner_email = address) THEN
        RETURN NULL;
    END IF;
    IF s.trial_days > 0 THEN
        INSERT INTO public.tenants(tenant_id, name, owner_email, plan, trial_ends_at, quota_bytes,
            daily_recipients, monthly_recipients, max_mailboxes, max_domains)
        VALUES (p_tenant, p_name, address, 'trial', clock_timestamp() + s.trial_days * interval '1 day',
            s.trial_quota_bytes, s.trial_daily_recipients, s.trial_monthly_recipients,
            s.trial_mailboxes, s.trial_domains);
    ELSE
        INSERT INTO public.tenants(tenant_id, name, owner_email, plan, quota_bytes, daily_recipients,
            monthly_recipients, max_mailboxes, max_domains)
        VALUES (p_tenant, p_name, address, 'free', s.free_quota_bytes, s.free_daily_recipients,
            s.free_monthly_recipients, s.free_mailboxes, s.free_domains);
    END IF;
    RETURN address;
END $$;
