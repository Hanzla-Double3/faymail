-- Phase 38: while sign-up is closed, the operator can let one address create
-- one account. The runtime role reaches this table only through the functions.
CREATE TABLE signup_invites (
    invite_id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    digest bytea NOT NULL UNIQUE CHECK (octet_length(digest) = 32),
    email text NOT NULL CHECK (email = lower(email) AND length(email) <= 254),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp() + interval '7 days',
    revoked_at timestamptz,
    used_at timestamptz,
    -- The account it made. No foreign key: the record outlives the account.
    tenant_id uuid
);
ALTER TABLE signup_invites ENABLE ROW LEVEL SECURITY;

-- The invite behind a sign-up link, checked again when the link is used.
ALTER TABLE email_tokens ADD COLUMN invite_id uuid REFERENCES signup_invites ON DELETE CASCADE;

-- fay_email_token for sign-up, with an invite. While sign-up is closed, an
-- invite that is wrong, used, expired, revoked or for another address gives
-- the same answer as none. fay_email_token stays for the previous release.
CREATE FUNCTION fay_signup_token(p_email text, p_token bytea, p_invite bytea) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    invite uuid;
BEGIN
    SELECT i.invite_id INTO invite FROM public.signup_invites i
        WHERE i.digest = p_invite AND i.email = p_email AND i.used_at IS NULL
            AND i.revoked_at IS NULL AND i.expires_at > clock_timestamp();
    IF invite IS NULL AND NOT (SELECT signups_open FROM public.platform_settings) THEN
        RETURN 'closed';
    END IF;
    DELETE FROM public.email_tokens WHERE expires_at < clock_timestamp() - interval '1 day';
    PERFORM pg_advisory_xact_lock(hashtext('fay_email_token:' || p_email));
    IF (SELECT count(*) FROM public.email_tokens e WHERE e.email = p_email
        AND e.created_at > clock_timestamp() - interval '1 hour') >= 3 THEN
        RETURN 'throttled';
    END IF;
    INSERT INTO public.email_tokens(digest, email, purpose, invite_id) VALUES (p_token, p_email, 'signup', invite);
    RETURN CASE WHEN EXISTS(SELECT 1 FROM public.tenants WHERE owner_email = p_email) THEN 'existing' ELSE 'new' END;
END $$;
REVOKE ALL ON FUNCTION fay_signup_token(text, bytea, bytea) FROM PUBLIC;

-- As in 0014, but a valid invite also lets its address in, once.
CREATE OR REPLACE FUNCTION fay_sign_up(p_token bytea, p_tenant uuid, p_name text) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    s public.platform_settings;
    address text;
    invite uuid;
BEGIN
    SELECT * INTO STRICT s FROM public.platform_settings;
    UPDATE public.email_tokens SET used_at = clock_timestamp()
        WHERE digest = p_token AND purpose = 'signup' AND used_at IS NULL AND expires_at > clock_timestamp()
        RETURNING email, invite_id INTO address, invite;
    IF address IS NULL OR EXISTS(SELECT 1 FROM public.tenants WHERE owner_email = address) THEN
        RETURN NULL;
    END IF;
    UPDATE public.signup_invites i SET used_at = clock_timestamp(), tenant_id = p_tenant
        WHERE i.invite_id = invite AND i.email = address AND i.used_at IS NULL
            AND i.revoked_at IS NULL AND i.expires_at > clock_timestamp()
        RETURNING i.invite_id INTO invite;
    IF NOT FOUND THEN
        IF NOT s.signups_open THEN
            RETURN NULL;
        END IF;
        invite := NULL;
    END IF;
    IF s.trial_days > 0 THEN
        INSERT INTO public.tenants(tenant_id, name, owner_email, plan, trial_ends_at, quota_bytes,
            daily_recipients, monthly_recipients, max_mailboxes, max_domains, max_send_only)
        VALUES (p_tenant, p_name, address, 'trial', clock_timestamp() + s.trial_days * interval '1 day',
            s.trial_quota_bytes, s.trial_daily_recipients, s.trial_monthly_recipients,
            s.trial_mailboxes, s.trial_domains, s.send_only_addresses);
    ELSE
        INSERT INTO public.tenants(tenant_id, name, owner_email, plan, quota_bytes, daily_recipients,
            monthly_recipients, max_mailboxes, max_domains, max_send_only)
        VALUES (p_tenant, p_name, address, 'free', s.free_quota_bytes, s.free_daily_recipients,
            s.free_monthly_recipients, s.free_mailboxes, s.free_domains, s.send_only_addresses);
    END IF;
    IF invite IS NOT NULL THEN
        INSERT INTO public.audit_events(tenant_id, action, subject)
            VALUES (p_tenant, 'tenant.invite_used', invite::text);
    END IF;
    RETURN address;
END $$;
