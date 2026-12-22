-- Platform sending through the operator's Resend account, as an alternative
-- to Amazon SES. Resend has no per-tenant isolation like SES tenants, so each
-- verified domain becomes a Resend domain and the existing bounce and
-- complaint holds are the protection.

-- Which provider the platform relay uses. Resend has no configuration set.
ALTER TABLE platform_relay
    ADD COLUMN provider text NOT NULL DEFAULT 'ses' CHECK (provider IN ('ses', 'resend'));
ALTER TABLE platform_relay ALTER COLUMN configuration_set DROP NOT NULL;
ALTER TABLE platform_relay ADD CONSTRAINT platform_relay_ses_set
    CHECK (provider <> 'ses' OR configuration_set IS NOT NULL);

ALTER TABLE domains
    ADD COLUMN resend_id text CHECK (resend_id ~ '^[A-Za-z0-9-]{1,64}$'),
    -- creating: a create call may have reached Resend and is not recorded yet.
    -- pending until Resend sees the records, then verified; failed when Resend
    -- gave up looking (it is asked again). conflict: the domain is already in
    -- the operator's Resend account outside FayMail. refused: Resend would not
    -- add it, usually because the plan's domain limit is reached.
    ADD COLUMN resend_state text
        CHECK (resend_state IN ('creating', 'pending', 'verified', 'failed', 'conflict', 'refused')),
    -- The DNS records to show: [{"type","name","value","priority"}], names in full.
    ADD COLUMN resend_records jsonb CHECK (jsonb_typeof(resend_records) = 'array'),
    ADD COLUMN resend_checked_at timestamptz;

-- The send worker and enqueue also need the provider now.
DROP FUNCTION fay_platform_relay();
CREATE FUNCTION fay_platform_relay() RETURNS TABLE(version uuid, configuration_set text, provider text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT version, configuration_set, provider FROM public.platform_relay
$$;

-- Verified domains of platform senders that Resend should know about, least
-- recently checked first. Verified domains are looked at again daily and
-- refused ones hourly, in case the operator raised the plan's limit.
CREATE FUNCTION fay_resend_domains() RETURNS TABLE(tenant_id uuid, domain text, resend_id text, resend_state text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT d.tenant_id, d.domain, d.resend_id, d.resend_state
    FROM public.domains d JOIN public.tenants t USING (tenant_id)
    WHERE EXISTS (SELECT 1 FROM public.platform_relay WHERE provider = 'resend')
        AND d.verified_at IS NOT NULL AND t.deleting_at IS NULL
        AND NOT EXISTS (SELECT 1 FROM public.relay_settings r WHERE r.tenant_id = t.tenant_id)
        AND d.resend_state IS DISTINCT FROM 'conflict'
        AND CASE d.resend_state
            WHEN 'verified' THEN d.resend_checked_at < clock_timestamp() - interval '1 day'
            WHEN 'refused' THEN d.resend_checked_at < clock_timestamp() - interval '1 hour'
            ELSE true END
    ORDER BY d.resend_checked_at NULLS FIRST LIMIT 100
$$;

-- Records what Resend said. Forgetting the state (NULL) starts over.
CREATE FUNCTION fay_resend_domain_seen(p_tenant uuid, p_domain text, p_state text, p_id text, p_records jsonb)
RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.domains SET resend_state = p_state,
        resend_id = CASE WHEN p_state IS NULL THEN NULL ELSE coalesce(p_id, resend_id) END,
        resend_records = CASE WHEN p_state IS NULL OR p_state IN ('conflict', 'refused') THEN NULL
            ELSE coalesce(p_records, resend_records) END,
        resend_checked_at = clock_timestamp()
    WHERE tenant_id = p_tenant AND domain = p_domain
$$;

-- The tenant a platform send belongs to, for Resend events, which name the
-- send by our Message-ID. Only sends of tenants on platform sending.
CREATE FUNCTION fay_platform_send_tenant(p_send uuid) RETURNS uuid
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT s.tenant_id FROM public.sends s
    WHERE s.send_id = p_send
        AND NOT EXISTS (SELECT 1 FROM public.relay_settings r WHERE r.tenant_id = s.tenant_id)
$$;

-- Resend domains left by deleted domains and tenants, for the API to remove.
CREATE TABLE resend_cleanup (
    cleanup_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner uuid NOT NULL,
    domain text NOT NULL,
    resend_id text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
ALTER TABLE resend_cleanup ENABLE ROW LEVEL SECURITY;

CREATE FUNCTION fay_resend_forget() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF OLD.resend_id IS NOT NULL AND OLD.resend_state IN ('pending', 'verified', 'failed') THEN
        INSERT INTO public.resend_cleanup(owner, domain, resend_id) VALUES (OLD.tenant_id, OLD.domain, OLD.resend_id);
    END IF;
    RETURN OLD;
END $$;
CREATE TRIGGER resend_forget AFTER DELETE ON domains FOR EACH ROW EXECUTE FUNCTION fay_resend_forget();

CREATE FUNCTION fay_resend_cleanups() RETURNS TABLE(cleanup_id bigint, owner uuid, domain text, resend_id text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT cleanup_id, owner, domain, resend_id FROM public.resend_cleanup ORDER BY cleanup_id LIMIT 100
$$;

CREATE FUNCTION fay_resend_cleaned(p_id bigint) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    DELETE FROM public.resend_cleanup WHERE cleanup_id = p_id
$$;

REVOKE ALL ON FUNCTION fay_platform_relay() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_resend_domains() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_resend_domain_seen(uuid, text, text, text, jsonb) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_platform_send_tenant(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_resend_forget() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_resend_cleanups() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_resend_cleaned(bigint) FROM PUBLIC;
