-- Mailbox users and recovery addresses. A mailbox user is an identity whose
-- email is the mailbox's address. Its keys read and send that mailbox and let
-- mail apps sign in with the same password. Reset links go to the recovery
-- address when there is one, since the mailbox itself may be what is lost.
ALTER TABLE identities ADD COLUMN recovery_email text
    CHECK (recovery_email = lower(recovery_email) AND length(recovery_email) <= 254);

-- Links from `faymail invite` last a week, so expired links are what get
-- cleaned up, not merely old ones.
CREATE OR REPLACE FUNCTION fay_email_token(address text, p_token bytea, p_purpose text) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    known boolean;
BEGIN
    IF p_purpose = 'signup' AND NOT (SELECT signups_open FROM public.platform_settings) THEN
        RETURN 'closed';
    END IF;
    DELETE FROM public.email_tokens WHERE expires_at < clock_timestamp() - interval '1 day';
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

CREATE OR REPLACE FUNCTION fay_password_token(p_email text, p_token bytea) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    DELETE FROM public.email_tokens WHERE expires_at < clock_timestamp() - interval '1 day';
    PERFORM pg_advisory_xact_lock(hashtext('fay_email_token:' || p_email));
    IF NOT EXISTS(SELECT 1 FROM public.identities WHERE email = p_email) THEN
        RETURN 'unknown';
    END IF;
    IF (SELECT count(*) FROM public.email_tokens e WHERE e.email = p_email
        AND e.created_at > clock_timestamp() - interval '1 hour') >= 3 THEN
        RETURN 'throttled';
    END IF;
    INSERT INTO public.email_tokens(digest, email, purpose) VALUES (p_token, p_email, 'password');
    RETURN 'sent';
END $$;

-- Records a set-password link and says where to send it. Returns the status
-- (throttled, sent or unknown) and the address. Three links per identity and
-- hour. Links last p_hours.
CREATE FUNCTION fay_password_reset(p_email text, p_token bytea, p_hours integer)
RETURNS TABLE(status text, send_to text)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    i public.identities;
BEGIN
    DELETE FROM public.email_tokens WHERE expires_at < clock_timestamp() - interval '1 day';
    PERFORM pg_advisory_xact_lock(hashtext('fay_email_token:' || p_email));
    SELECT * INTO i FROM public.identities WHERE email = p_email;
    IF NOT FOUND THEN
        RETURN QUERY SELECT 'unknown'::text, NULL::text;
        RETURN;
    END IF;
    IF (SELECT count(*) FROM public.email_tokens e WHERE e.email = p_email
        AND e.created_at > clock_timestamp() - interval '1 hour') >= 3 THEN
        RETURN QUERY SELECT 'throttled'::text, NULL::text;
        RETURN;
    END IF;
    INSERT INTO public.email_tokens(digest, email, purpose, expires_at)
        VALUES (p_token, p_email, 'password', clock_timestamp() + p_hours * interval '1 hour');
    RETURN QUERY SELECT 'sent'::text, coalesce(i.recovery_email, i.email);
END $$;

-- Finds or creates the identity for an address. An existing identity keeps
-- its password and recovery address.
CREATE FUNCTION fay_identity_ensure(p_email text, p_recovery text)
RETURNS TABLE(identity_id uuid, created boolean)
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    WITH made AS (
        INSERT INTO public.identities(email, recovery_email) VALUES (p_email, p_recovery)
        ON CONFLICT (email) DO NOTHING RETURNING identities.identity_id)
    SELECT identity_id, true FROM made
    UNION ALL
    SELECT i.identity_id, false FROM public.identities i
        WHERE i.email = p_email AND NOT EXISTS (SELECT 1 FROM made)
$$;

-- The identity behind a key whose session was already checked. p_tenant is
-- NULL for a platform key, and must be the transaction's tenant otherwise.
CREATE FUNCTION fay_key_identity(p_tenant uuid, p_key uuid)
RETURNS TABLE(identity_id uuid, email text, recovery_email text, password_hash text, password_set_at timestamptz)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT i.identity_id, i.email, i.recovery_email, i.password_hash, i.password_set_at
    FROM public.identities i
    WHERE i.identity_id = CASE WHEN p_tenant IS NULL
        THEN (SELECT p.identity_id FROM public.platform_keys p WHERE p.key_id = p_key AND p.revoked_at IS NULL)
        ELSE (SELECT k.identity_id FROM public.api_keys k WHERE k.tenant_id = p_tenant AND k.key_id = p_key
            AND k.revoked_at IS NULL AND p_tenant = nullif(current_setting('fay.tenant', true), '')::uuid) END
$$;

-- A new password chosen while signed in. Ends every session, like a link.
CREATE FUNCTION fay_account_password(p_identity uuid, p_hash text) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE public.identities SET password_hash = p_hash, password_set_at = clock_timestamp(),
        failures = 0, failed_since = NULL, locked_until = NULL WHERE identity_id = p_identity;
    DELETE FROM public.sessions s USING public.api_keys k
        WHERE s.tenant_id = k.tenant_id AND s.key_id = k.key_id AND k.identity_id = p_identity;
    DELETE FROM public.platform_sessions s USING public.platform_keys k
        WHERE s.key_id = k.key_id AND k.identity_id = p_identity;
END $$;

-- Changes the recovery address. Returns the previous one.
CREATE FUNCTION fay_account_recovery(p_identity uuid, p_recovery text) RETURNS text
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.identities n SET recovery_email = p_recovery
    FROM public.identities o WHERE n.identity_id = p_identity AND o.identity_id = n.identity_id
    RETURNING o.recovery_email
$$;

-- The people of one tenant, one entry each, for its admins. Only answers for
-- the tenant the transaction is limited to.
CREATE FUNCTION fay_tenant_members(p_tenant uuid) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(m ORDER BY m->>'email'), '[]') FROM (
        SELECT jsonb_build_object('identity_id', i.identity_id, 'email', i.email,
            'recovery_email', i.recovery_email, 'password_set', i.password_hash IS NOT NULL,
            'last_sign_in_at', i.last_sign_in_at,
            'admin', bool_or(k.scope = 'admin'),
            'mailbox_id', (array_agg(k.mailbox_id) FILTER (WHERE k.mailbox_id IS NOT NULL))[1],
            'key_ids', jsonb_agg(k.key_id), 'added_at', min(k.created_at)) m
        FROM public.api_keys k JOIN public.identities i USING (identity_id)
        WHERE k.tenant_id = p_tenant AND k.revoked_at IS NULL
            AND p_tenant = nullif(current_setting('fay.tenant', true), '')::uuid
        GROUP BY i.identity_id) people
$$;

DO $$
DECLARE fn text;
BEGIN
    FOREACH fn IN ARRAY ARRAY['fay_password_reset(text,bytea,integer)','fay_identity_ensure(text,text)',
        'fay_key_identity(uuid,uuid)','fay_account_password(uuid,text)','fay_account_recovery(uuid,text)',
        'fay_tenant_members(uuid)']
    LOOP
        EXECUTE format('REVOKE ALL ON FUNCTION %s FROM PUBLIC', fn);
    END LOOP;
END $$;
