-- Hosted mode. Tenants that signed up have a plan, and the platform sets their
-- limits. Tenants created with tenant-create have no plan and manage their own.
ALTER TABLE tenants
    ADD COLUMN owner_email text CHECK (owner_email = lower(owner_email) AND length(owner_email) <= 254),
    ADD COLUMN plan text CHECK (plan IN ('trial','free','custom')),
    ADD COLUMN trial_ends_at timestamptz,
    ADD COLUMN suspended_at timestamptz,
    ADD COLUMN max_mailboxes integer CHECK (max_mailboxes >= 0),
    ADD COLUMN max_domains integer CHECK (max_domains >= 0),
    ADD CONSTRAINT tenants_trial_check CHECK ((plan = 'trial') = (trial_ends_at IS NOT NULL));
CREATE UNIQUE INDEX tenants_owner ON tenants(owner_email) WHERE owner_email IS NOT NULL;
CREATE INDEX tenants_trials ON tenants(trial_ends_at) WHERE plan = 'trial';

-- The API role may change its own storage and sending limits only while the
-- tenant has no plan. Platform functions run as the table owner.
CREATE FUNCTION fay_plan_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.plan IS NOT NULL
        AND (NEW.quota_bytes <> OLD.quota_bytes OR NEW.daily_recipients <> OLD.daily_recipients)
        AND current_user <> (SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = 'public.tenants'::regclass)
    THEN
        RAISE EXCEPTION 'limits are managed by the platform' USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER plan_guard BEFORE UPDATE OF quota_bytes,daily_recipients ON tenants
    FOR EACH ROW EXECUTE FUNCTION fay_plan_guard();

-- One row. Allowances for new trials and for accounts after their trial.
CREATE TABLE platform_settings (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    signups_open boolean NOT NULL DEFAULT false,
    trial_days integer NOT NULL DEFAULT 14 CHECK (trial_days BETWEEN 0 AND 365),
    trial_quota_bytes bigint NOT NULL DEFAULT 1073741824 CHECK (trial_quota_bytes > 0),
    trial_daily_recipients integer NOT NULL DEFAULT 200 CHECK (trial_daily_recipients >= 0),
    trial_mailboxes integer NOT NULL DEFAULT 5 CHECK (trial_mailboxes >= 0),
    trial_domains integer NOT NULL DEFAULT 2 CHECK (trial_domains >= 0),
    free_enabled boolean NOT NULL DEFAULT true,
    free_quota_bytes bigint NOT NULL DEFAULT 104857600 CHECK (free_quota_bytes > 0),
    free_daily_recipients integer NOT NULL DEFAULT 50 CHECK (free_daily_recipients >= 0),
    free_mailboxes integer NOT NULL DEFAULT 1 CHECK (free_mailboxes >= 0),
    free_domains integer NOT NULL DEFAULT 1 CHECK (free_domains >= 0),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    -- Sign-ups need somewhere to land.
    CHECK (trial_days > 0 OR free_enabled)
);
INSERT INTO platform_settings DEFAULT VALUES;

-- Links sent by email. Only the digest of the token is kept.
CREATE TABLE email_tokens (
    digest bytea PRIMARY KEY CHECK (octet_length(digest) = 32),
    email text NOT NULL CHECK (email = lower(email) AND length(email) <= 254),
    purpose text NOT NULL CHECK (purpose IN ('signup','signin')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp() + interval '1 hour',
    used_at timestamptz
);
CREATE INDEX email_tokens_recent ON email_tokens(email, created_at);

-- Operator keys for the platform console. They reach no mail.
CREATE TABLE platform_keys (
    key_id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    prefix text NOT NULL,
    digest bytea NOT NULL UNIQUE CHECK (octet_length(digest) = 32),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_used_at timestamptz,
    revoked_at timestamptz
);
CREATE TABLE platform_sessions (
    digest bytea PRIMARY KEY CHECK (octet_length(digest) = 32),
    key_id uuid NOT NULL REFERENCES platform_keys,
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp() + interval '12 hours'
);

-- The API role gets no privileges on these tables. Row security without a
-- policy is a second barrier. Only the functions below reach them.
ALTER TABLE platform_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE email_tokens ENABLE ROW LEVEL SECURITY;
ALTER TABLE platform_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE platform_sessions ENABLE ROW LEVEL SECURITY;

-- A platform key or session digest, or NULL. Records the use.
CREATE FUNCTION fay_platform_auth(p_key uuid, p_token bytea) RETURNS uuid
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.platform_keys k SET last_used_at = clock_timestamp()
    WHERE revoked_at IS NULL AND CASE WHEN p_key IS NULL THEN digest = p_token
        ELSE key_id = p_key AND EXISTS(SELECT 1 FROM public.platform_sessions s
            WHERE s.key_id = k.key_id AND s.digest = p_token AND s.expires_at > clock_timestamp()) END
    RETURNING key_id
$$;

CREATE FUNCTION fay_platform_session(p_key uuid, p_token bytea, p_open boolean) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    DELETE FROM public.platform_sessions WHERE expires_at < clock_timestamp() OR (NOT p_open AND digest = p_token);
    IF p_open THEN
        INSERT INTO public.platform_sessions(digest, key_id) VALUES (p_token, p_key);
    END IF;
END $$;

CREATE FUNCTION fay_platform_settings() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT to_jsonb(s) - 'singleton' FROM public.platform_settings s
$$;

-- Accepts any subset of the settings. Checks reject invalid values.
CREATE FUNCTION fay_platform_configure(changes jsonb) RETURNS jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    cur public.platform_settings;
BEGIN
    SELECT * INTO STRICT cur FROM public.platform_settings FOR UPDATE;
    cur := jsonb_populate_record(cur, changes - 'singleton' - 'updated_at');
    cur.updated_at := clock_timestamp();
    UPDATE public.platform_settings SET (signups_open, trial_days, trial_quota_bytes, trial_daily_recipients,
        trial_mailboxes, trial_domains, free_enabled, free_quota_bytes, free_daily_recipients,
        free_mailboxes, free_domains, updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

-- Every tenant with its plan and usage. No credentials, addresses or mail.
CREATE FUNCTION fay_platform_tenants() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(t ORDER BY t.created_at DESC), '[]') FROM (
        SELECT t.tenant_id, t.name, t.owner_email, t.plan, t.trial_ends_at, t.suspended_at,
            t.quota_bytes, t.used_bytes, t.daily_recipients, t.max_mailboxes, t.max_domains, t.created_at,
            CASE WHEN t.sent_on = (clock_timestamp() AT TIME ZONE 'UTC')::date THEN t.sent_recipients ELSE 0 END AS sent_today,
            (SELECT count(*) FROM public.mailboxes m WHERE m.tenant_id = t.tenant_id) AS mailboxes,
            (SELECT count(*) FROM public.domains d WHERE d.tenant_id = t.tenant_id) AS domains
        FROM public.tenants t) t
$$;

-- Changes one tenant. Keys: plan, quota_bytes, daily_recipients, max_mailboxes,
-- max_domains, trial_ends_at, suspended. Moving to a plan without naming limits
-- applies that plan's allowance.
CREATE FUNCTION fay_platform_update(p_tenant uuid, changes jsonb) RETURNS jsonb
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
        ELSIF next_plan = 'free' THEN
            t.quota_bytes := s.free_quota_bytes; t.daily_recipients := s.free_daily_recipients;
            t.max_mailboxes := s.free_mailboxes; t.max_domains := s.free_domains;
        END IF;
    END IF;
    IF changes ? 'trial_ends_at' THEN
        IF t.plan <> 'trial' THEN RAISE EXCEPTION 'not on trial' USING ERRCODE = 'check_violation'; END IF;
        t.trial_ends_at := (changes->>'trial_ends_at')::timestamptz;
    END IF;
    IF changes ? 'quota_bytes' THEN t.quota_bytes := (changes->>'quota_bytes')::bigint; END IF;
    IF changes ? 'daily_recipients' THEN t.daily_recipients := (changes->>'daily_recipients')::integer; END IF;
    IF changes ? 'max_mailboxes' THEN t.max_mailboxes := (changes->>'max_mailboxes')::integer; END IF;
    IF changes ? 'max_domains' THEN t.max_domains := (changes->>'max_domains')::integer; END IF;
    IF changes ? 'suspended' THEN
        t.suspended_at := CASE WHEN (changes->>'suspended')::boolean
            THEN coalesce(t.suspended_at, clock_timestamp()) END;
    END IF;
    UPDATE public.tenants SET plan = t.plan, trial_ends_at = t.trial_ends_at, quota_bytes = t.quota_bytes,
        daily_recipients = t.daily_recipients, max_mailboxes = t.max_mailboxes, max_domains = t.max_domains,
        suspended_at = t.suspended_at WHERE tenant_id = p_tenant;
    INSERT INTO public.audit_events(tenant_id, action, subject) VALUES (p_tenant, 'platform.updated', changes::text);
    RETURN (SELECT x FROM jsonb_array_elements(public.fay_platform_tenants()) x WHERE x->>'tenant_id' = p_tenant::text);
END $$;

-- Records a link request. Returns closed, throttled, new or existing. Three
-- links per address and hour.
CREATE FUNCTION fay_email_token(address text, p_token bytea, p_purpose text) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    known boolean;
BEGIN
    IF p_purpose = 'signup' AND NOT (SELECT signups_open FROM public.platform_settings) THEN
        RETURN 'closed';
    END IF;
    DELETE FROM public.email_tokens WHERE created_at < clock_timestamp() - interval '1 day';
    PERFORM pg_advisory_xact_lock(hashtext('fay_email_token:' || address));
    IF (SELECT count(*) FROM public.email_tokens e WHERE e.email = address
        AND e.created_at > clock_timestamp() - interval '1 hour') >= 3 THEN
        RETURN 'throttled';
    END IF;
    known := EXISTS(SELECT 1 FROM public.tenants WHERE owner_email = address);
    IF p_purpose = 'signin' AND NOT known THEN
        RETURN 'unknown';
    END IF;
    INSERT INTO public.email_tokens(digest, email, purpose) VALUES (p_token, address, p_purpose);
    RETURN CASE WHEN known THEN 'existing' ELSE 'new' END;
END $$;

-- Uses a sign-up link and creates the tenant on the trial, or on the free
-- allowance when trials are off. Returns the owner address, or NULL.
CREATE FUNCTION fay_sign_up(p_token bytea, p_tenant uuid, p_name text) RETURNS text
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
            daily_recipients, max_mailboxes, max_domains)
        VALUES (p_tenant, p_name, address, 'trial', clock_timestamp() + s.trial_days * interval '1 day',
            s.trial_quota_bytes, s.trial_daily_recipients, s.trial_mailboxes, s.trial_domains);
    ELSE
        INSERT INTO public.tenants(tenant_id, name, owner_email, plan, quota_bytes, daily_recipients,
            max_mailboxes, max_domains)
        VALUES (p_tenant, p_name, address, 'free', s.free_quota_bytes, s.free_daily_recipients,
            s.free_mailboxes, s.free_domains);
    END IF;
    RETURN address;
END $$;

-- Uses a sign-in link. Returns the owner's tenant, or NULL.
CREATE FUNCTION fay_sign_in(p_token bytea) RETURNS uuid
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    WITH used AS (
        UPDATE public.email_tokens SET used_at = clock_timestamp()
        WHERE digest = p_token AND purpose = 'signin' AND used_at IS NULL AND expires_at > clock_timestamp()
        RETURNING email)
    SELECT t.tenant_id FROM public.tenants t JOIN used ON t.owner_email = used.email
$$;

DO $$
DECLARE fn text;
BEGIN
    FOREACH fn IN ARRAY ARRAY['fay_platform_auth(uuid,bytea)','fay_platform_session(uuid,bytea,boolean)',
        'fay_platform_settings()','fay_platform_configure(jsonb)','fay_platform_tenants()',
        'fay_platform_update(uuid,jsonb)','fay_email_token(text,bytea,text)','fay_sign_up(bytea,uuid,text)',
        'fay_sign_in(bytea)']
    LOOP
        EXECUTE format('REVOKE ALL ON FUNCTION %s FROM PUBLIC', fn);
    END LOOP;
END $$;
