-- People who sign in to the dashboard with an email address and password.
-- What they can open is a set of keys bound to them: an admin key per tenant
-- they run, and a platform key if they run the server. Those keys have no
-- usable token; they only back dashboard sessions.
CREATE TABLE identities (
    identity_id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    email text NOT NULL UNIQUE CHECK (email = lower(email) AND length(email) <= 254),
    -- An argon2id PHC string, NULL until the person sets a password.
    password_hash text,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    password_set_at timestamptz,
    last_sign_in_at timestamptz,
    failures integer NOT NULL DEFAULT 0,
    failed_since timestamptz,
    locked_until timestamptz
);
-- Sealed like the platform tables: no privileges and no policy.
ALTER TABLE identities ENABLE ROW LEVEL SECURITY;

ALTER TABLE api_keys ADD COLUMN identity_id uuid;
CREATE INDEX api_keys_identity ON api_keys(identity_id) WHERE identity_id IS NOT NULL;
ALTER TABLE platform_keys ADD COLUMN identity_id uuid;

ALTER TABLE email_tokens DROP CONSTRAINT email_tokens_purpose_check;
ALTER TABLE email_tokens ADD CONSTRAINT email_tokens_purpose_check
    CHECK (purpose IN ('signup','signin','password')) NOT VALID;
ALTER TABLE email_tokens VALIDATE CONSTRAINT email_tokens_purpose_check;

-- The stored hash for an address, and whether it is locked for now. No row
-- for unknown addresses or people who have not set a password yet.
CREATE FUNCTION fay_identity_password(p_email text)
RETURNS TABLE(identity_id uuid, password_hash text, locked boolean)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT i.identity_id, i.password_hash, coalesce(i.locked_until > clock_timestamp(), false)
    FROM public.identities i WHERE i.email = p_email AND i.password_hash IS NOT NULL
$$;

-- Records a sign-in attempt. Ten failures within 15 minutes lock the
-- identity for 15 minutes. Returns the failures in the current window.
CREATE FUNCTION fay_identity_attempt(p_identity uuid, p_ok boolean) RETURNS integer
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    n integer;
BEGIN
    IF p_ok THEN
        UPDATE public.identities SET failures = 0, failed_since = NULL, locked_until = NULL,
            last_sign_in_at = clock_timestamp() WHERE identity_id = p_identity;
        RETURN 0;
    END IF;
    UPDATE public.identities SET
        failures = CASE WHEN failed_since > clock_timestamp() - interval '15 minutes' THEN failures + 1 ELSE 1 END,
        failed_since = CASE WHEN failed_since > clock_timestamp() - interval '15 minutes' THEN failed_since ELSE clock_timestamp() END
    WHERE identity_id = p_identity RETURNING failures INTO n;
    IF n >= 10 THEN
        UPDATE public.identities SET locked_until = clock_timestamp() + interval '15 minutes', failures = 0,
            failed_since = NULL WHERE identity_id = p_identity;
    END IF;
    RETURN n;
END $$;

-- The live keys an identity signs in with. tenant_id is NULL for a platform key.
CREATE FUNCTION fay_identity_keys(p_identity uuid) RETURNS TABLE(tenant_id uuid, key_id uuid)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT NULL::uuid, p.key_id FROM public.platform_keys p
        WHERE p.identity_id = p_identity AND p.revoked_at IS NULL
    UNION ALL
    SELECT k.tenant_id, k.key_id FROM public.api_keys k JOIN public.tenants t USING (tenant_id)
        WHERE k.identity_id = p_identity AND k.revoked_at IS NULL AND t.deleting_at IS NULL
$$;

-- Records a set-password link for a known identity. Returns throttled, sent
-- or unknown. Three links per address and hour, shared with sign-in links.
CREATE FUNCTION fay_password_token(p_email text, p_token bytea) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    DELETE FROM public.email_tokens WHERE created_at < clock_timestamp() - interval '1 day';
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

-- The address a set-password link is for, while it can still be used.
CREATE FUNCTION fay_password_link(p_token bytea) RETURNS text
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT email FROM public.email_tokens
    WHERE digest = p_token AND purpose = 'password' AND used_at IS NULL AND expires_at > clock_timestamp()
$$;

-- Uses a set-password link: stores the new hash, clears any lock and ends
-- every session the identity had. Returns the identity, or NULL.
CREATE FUNCTION fay_set_password(p_token bytea, p_hash text) RETURNS uuid
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    address text;
    id uuid;
BEGIN
    UPDATE public.email_tokens SET used_at = clock_timestamp()
        WHERE digest = p_token AND purpose = 'password' AND used_at IS NULL AND expires_at > clock_timestamp()
        RETURNING email INTO address;
    IF address IS NULL THEN
        RETURN NULL;
    END IF;
    -- Choosing a password signs this browser in.
    UPDATE public.identities SET password_hash = p_hash, password_set_at = clock_timestamp(),
        last_sign_in_at = clock_timestamp(), failures = 0, failed_since = NULL, locked_until = NULL
        WHERE email = address RETURNING identity_id INTO id;
    DELETE FROM public.sessions s USING public.api_keys k
        WHERE s.tenant_id = k.tenant_id AND s.key_id = k.key_id AND k.identity_id = id;
    DELETE FROM public.platform_sessions s USING public.platform_keys k
        WHERE s.key_id = k.key_id AND k.identity_id = id;
    RETURN id;
END $$;

-- The people who sign in to one tenant, for its admins. Only answers for the
-- tenant the transaction is limited to.
CREATE FUNCTION fay_tenant_people(p_tenant uuid) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(jsonb_build_object('key_id', k.key_id, 'email', i.email, 'scope', k.scope,
        'mailbox_id', k.mailbox_id, 'password_set', i.password_hash IS NOT NULL,
        'last_sign_in_at', i.last_sign_in_at, 'created_at', k.created_at) ORDER BY i.email), '[]')
    FROM public.api_keys k JOIN public.identities i USING (identity_id)
    WHERE k.tenant_id = p_tenant AND k.revoked_at IS NULL
        AND p_tenant = nullif(current_setting('fay.tenant', true), '')::uuid
$$;

-- When each identity last signed in, for the operator console.
CREATE FUNCTION fay_identities() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(jsonb_build_object('identity_id', identity_id, 'email', email,
        'password_set', password_hash IS NOT NULL, 'last_sign_in_at', last_sign_in_at) ORDER BY email), '[]')
    FROM public.identities
$$;

DO $$
DECLARE fn text;
BEGIN
    FOREACH fn IN ARRAY ARRAY['fay_identity_password(text)','fay_identity_attempt(uuid,boolean)',
        'fay_identity_keys(uuid)','fay_password_token(text,bytea)','fay_set_password(bytea,text)','fay_password_link(bytea)','fay_tenant_people(uuid)','fay_identities()']
    LOOP
        EXECUTE format('REVOKE ALL ON FUNCTION %s FROM PUBLIC', fn);
    END LOOP;
END $$;
