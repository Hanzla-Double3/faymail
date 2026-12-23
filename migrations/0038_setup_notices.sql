-- One email per domain when its owner proved it but never added the records
-- that let it send.
ALTER TABLE domains ADD COLUMN setup_noticed_at timestamptz;
-- Domains verified before this release get none.
UPDATE domains SET setup_noticed_at = clock_timestamp() WHERE verified_at IS NOT NULL;

-- Domains on platform sending, verified at least an hour ago and still
-- waiting for their sending records. Older ones than a week are left alone.
CREATE FUNCTION fay_setup_notices() RETURNS TABLE(tenant_id uuid, domain text, owner_email text,
    ses_dkim text[], ses_state text, resend_records jsonb, resend_state text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT d.tenant_id, d.domain, t.owner_email, d.ses_dkim, d.ses_state, d.resend_records, d.resend_state
    FROM public.domains d JOIN public.tenants t USING (tenant_id)
    WHERE d.setup_noticed_at IS NULL AND t.owner_email IS NOT NULL
        AND d.verified_at < clock_timestamp() - interval '1 hour'
        AND d.verified_at > clock_timestamp() - interval '7 days'
        AND coalesce(d.resend_state, d.ses_state) IN ('pending', 'failed')
        AND (cardinality(d.ses_dkim) > 0 OR jsonb_array_length(d.resend_records) > 0)
        AND t.deleting_at IS NULL AND t.suspended_at IS NULL AND t.paused_at IS NULL
        AND NOT EXISTS (SELECT 1 FROM public.relay_settings r WHERE r.tenant_id = t.tenant_id)
    ORDER BY d.verified_at LIMIT 100
$$;
REVOKE ALL ON FUNCTION fay_setup_notices() FROM PUBLIC;

CREATE FUNCTION fay_setup_noticed(p_tenant uuid, p_domain text) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.domains SET setup_noticed_at = clock_timestamp()
    WHERE tenant_id = p_tenant AND domain = p_domain
$$;
REVOKE ALL ON FUNCTION fay_setup_noticed(uuid, text) FROM PUBLIC;
