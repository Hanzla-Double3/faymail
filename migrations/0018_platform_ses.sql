-- Platform sending: tenants without their own relay send through the
-- operator's Amazon SES account. Each gets an SES tenant, so SES measures and
-- pauses it on its own, and each verified domain gets an SES identity with
-- Easy DKIM.

-- Written by `faymail relays` when it renders the platform relay. The runtime
-- role reads it only through fay_platform_relay().
CREATE TABLE platform_relay (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    -- Names the relay socket, like relay_settings.version.
    version uuid NOT NULL,
    region text NOT NULL,
    configuration_set text NOT NULL CHECK (configuration_set ~ '^[A-Za-z0-9_-]{1,64}$'),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
ALTER TABLE platform_relay ENABLE ROW LEVEL SECURITY;

ALTER TABLE tenants
    ADD COLUMN ses_tenant text CHECK (ses_tenant ~ '^[A-Za-z0-9_-]{1,64}$'),
    ADD COLUMN ses_tenant_arn text,
    -- ENABLED, REINSTATED or DISABLED, as SES last reported it.
    ADD COLUMN ses_status text,
    ADD COLUMN ses_checked_at timestamptz;

ALTER TABLE domains
    -- pending until SES sees the DKIM records, then verified. conflict means the
    -- domain is already an identity in the operator's account for something else.
    ADD COLUMN ses_state text CHECK (ses_state IN ('pending', 'verified', 'conflict')),
    ADD COLUMN ses_dkim text[] CHECK (cardinality(ses_dkim) <= 10),
    ADD COLUMN ses_checked_at timestamptz;

-- What the send worker and enqueue need: the socket version and the shared
-- configuration set. Null when platform sending is not set up.
CREATE FUNCTION fay_platform_relay() RETURNS TABLE(version uuid, configuration_set text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT version, configuration_set FROM public.platform_relay
$$;

-- Tenants that send through the platform: no relay of their own, a verified
-- domain, and not being deleted.
CREATE FUNCTION fay_ses_tenants() RETURNS TABLE(tenant_id uuid, ses_tenant text, ses_tenant_arn text,
    ses_status text, ses_checked_at timestamptz)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT t.tenant_id, t.ses_tenant, t.ses_tenant_arn, t.ses_status, t.ses_checked_at
    FROM public.tenants t
    WHERE EXISTS (SELECT 1 FROM public.platform_relay)
        AND t.deleting_at IS NULL
        AND NOT EXISTS (SELECT 1 FROM public.relay_settings r WHERE r.tenant_id = t.tenant_id)
        AND EXISTS (SELECT 1 FROM public.domains d WHERE d.tenant_id = t.tenant_id AND d.verified_at IS NOT NULL)
    ORDER BY t.ses_checked_at NULLS FIRST LIMIT 100
$$;

CREATE FUNCTION fay_ses_tenant_made(p_tenant uuid, p_name text, p_arn text) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.tenants SET ses_tenant = p_name, ses_tenant_arn = p_arn WHERE tenant_id = p_tenant
$$;

-- Verified domains of platform senders, least recently checked first.
CREATE FUNCTION fay_ses_domains() RETURNS TABLE(tenant_id uuid, domain text, ses_tenant text,
    ses_tenant_arn text, ses_state text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT d.tenant_id, d.domain, t.ses_tenant, t.ses_tenant_arn, d.ses_state
    FROM public.domains d JOIN public.tenants t USING (tenant_id)
    WHERE d.verified_at IS NOT NULL AND t.ses_tenant_arn IS NOT NULL AND t.deleting_at IS NULL
        AND NOT EXISTS (SELECT 1 FROM public.relay_settings r WHERE r.tenant_id = t.tenant_id)
        AND (d.ses_state IS DISTINCT FROM 'verified' OR d.ses_checked_at < clock_timestamp() - interval '1 day')
        AND d.ses_state IS DISTINCT FROM 'conflict'
    ORDER BY d.ses_checked_at NULLS FIRST LIMIT 100
$$;

CREATE FUNCTION fay_ses_domain_seen(p_tenant uuid, p_domain text, p_state text, p_dkim text[]) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.domains SET ses_state = p_state, ses_dkim = coalesce(p_dkim, ses_dkim),
        ses_checked_at = clock_timestamp()
    WHERE tenant_id = p_tenant AND domain = p_domain
$$;

-- Mirrors SES's sending status into holds. A pause by SES holds sending with
-- reason provider; SES enabling it again releases only that kind of hold.
CREATE FUNCTION fay_ses_status(p_tenant uuid, p_status text, p_cause text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    held boolean := false;
BEGIN
    UPDATE public.tenants SET ses_status = p_status, ses_checked_at = clock_timestamp() WHERE tenant_id = p_tenant;
    IF p_status = 'DISABLED' THEN
        UPDATE public.tenants SET send_held_at = clock_timestamp(), send_hold_noticed_at = NULL,
            send_hold = jsonb_build_object('reason', 'provider', 'cause', left(p_cause, 200))
        WHERE tenant_id = p_tenant AND send_held_at IS NULL;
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

-- SES resources left by deleted domains and tenants, for the API to remove.
-- `owner` is the FayMail tenant; the identity is removed only if its tag says
-- FayMail made it for that tenant.
CREATE TABLE ses_cleanup (
    cleanup_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('identity', 'tenant')),
    name text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
ALTER TABLE ses_cleanup ENABLE ROW LEVEL SECURITY;

CREATE FUNCTION fay_ses_forget_identity() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF OLD.ses_state IN ('pending', 'verified') THEN
        INSERT INTO public.ses_cleanup(owner, kind, name) VALUES (OLD.tenant_id, 'identity', OLD.domain);
    END IF;
    RETURN OLD;
END $$;
CREATE FUNCTION fay_ses_forget_tenant() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF OLD.ses_tenant IS NOT NULL THEN
        INSERT INTO public.ses_cleanup(owner, kind, name) VALUES (OLD.tenant_id, 'tenant', OLD.ses_tenant);
    END IF;
    RETURN OLD;
END $$;
CREATE TRIGGER ses_forget AFTER DELETE ON domains FOR EACH ROW EXECUTE FUNCTION fay_ses_forget_identity();
CREATE TRIGGER ses_forget AFTER DELETE ON tenants FOR EACH ROW EXECUTE FUNCTION fay_ses_forget_tenant();

CREATE FUNCTION fay_ses_cleanups() RETURNS TABLE(cleanup_id bigint, owner uuid, kind text, name text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    -- Identities first: a tenant goes once nothing of it is left.
    SELECT cleanup_id, owner, kind, name FROM public.ses_cleanup ORDER BY kind, cleanup_id LIMIT 100
$$;

CREATE FUNCTION fay_ses_cleaned(p_id bigint) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    DELETE FROM public.ses_cleanup WHERE cleanup_id = p_id
$$;

REVOKE ALL ON FUNCTION fay_platform_relay() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_tenants() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_tenant_made(uuid, text, text) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_domains() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_domain_seen(uuid, text, text, text[]) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_status(uuid, text, text) FROM PUBLIC;

-- The ramp covers only accounts made after it was turned on, so existing
-- accounts keep their limits.
ALTER TABLE platform_settings ADD COLUMN ramp_since timestamptz;
UPDATE platform_settings SET ramp_since = clock_timestamp() WHERE ramp_days IS NOT NULL;

CREATE FUNCTION fay_ramp_since() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.ramp_since := CASE WHEN NEW.ramp_days IS NULL THEN NULL
        WHEN OLD.ramp_days IS NULL THEN clock_timestamp() ELSE OLD.ramp_since END;
    RETURN NEW;
END $$;
CREATE TRIGGER ramp_since BEFORE UPDATE ON platform_settings FOR EACH ROW EXECUTE FUNCTION fay_ramp_since();

-- As in 0017, for accounts made since the ramp was turned on.
CREATE OR REPLACE FUNCTION fay_daily_limit(p_tenant uuid) RETURNS integer
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT CASE WHEN s.ramp_days IS NULL OR t.ramp_lifted OR t.created_at < s.ramp_since
            OR t.created_at <= clock_timestamp() - s.ramp_days * interval '1 day' THEN t.daily_recipients
        ELSE least(t.daily_recipients::numeric, s.ramp_daily_recipients
            * power(2::numeric, floor(extract(epoch FROM clock_timestamp() - t.created_at) / 604800)))::integer
        END
    FROM public.tenants t LEFT JOIN public.platform_settings s ON true WHERE t.tenant_id = p_tenant
$$;
REVOKE ALL ON FUNCTION fay_ses_forget_identity() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_forget_tenant() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_cleanups() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_ses_cleaned(bigint) FROM PUBLIC;
