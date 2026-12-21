-- Two-step sign-in: after the password, a six-digit code sent by email, or
-- one of ten single-use backup codes. It protects dashboard sign-in only;
-- mail apps keep using the password alone.
ALTER TABLE identities ADD COLUMN two_factor_at timestamptz;

-- Codes waiting to be entered. `challenge` is the digest of a token only the
-- browser holds, and `code` the digest of that token with the code, so the
-- table alone cannot be used to guess codes. A NULL code means none was sent
-- (too many asked for), so only a backup code can finish.
CREATE TABLE sign_in_codes (
    challenge bytea PRIMARY KEY,
    identity_id uuid NOT NULL REFERENCES identities ON DELETE CASCADE,
    purpose text NOT NULL CHECK (purpose IN ('signin', 'enable')),
    code bytea,
    tries integer NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp() + interval '10 minutes'
);
CREATE INDEX sign_in_codes_identity ON sign_in_codes(identity_id, created_at);
ALTER TABLE sign_in_codes ENABLE ROW LEVEL SECURITY;

-- Digests of the single-use backup codes.
CREATE TABLE backup_codes (
    identity_id uuid NOT NULL REFERENCES identities ON DELETE CASCADE,
    digest bytea NOT NULL,
    used_at timestamptz,
    PRIMARY KEY (identity_id, digest)
);
ALTER TABLE backup_codes ENABLE ROW LEVEL SECURITY;

-- Whether two-step sign-in is on, where codes go and how many backup codes
-- are left.
CREATE FUNCTION fay_two_factor(p_identity uuid)
RETURNS TABLE(enabled boolean, send_to text, codes_left integer)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT i.two_factor_at IS NOT NULL, coalesce(i.recovery_email, i.email),
        (SELECT count(*)::int FROM public.backup_codes b WHERE b.identity_id = i.identity_id AND b.used_at IS NULL)
    FROM public.identities i WHERE i.identity_id = p_identity
$$;

-- Records a code to be entered within ten minutes, replacing the identity's
-- earlier one for the same purpose. Five codes per identity and hour; past
-- that the challenge is still made, without a code, and 'throttled' is
-- returned.
CREATE FUNCTION fay_code_start(p_identity uuid, p_purpose text, p_challenge bytea, p_code bytea) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    throttled boolean;
BEGIN
    DELETE FROM public.sign_in_codes WHERE expires_at < clock_timestamp() - interval '1 hour';
    PERFORM pg_advisory_xact_lock(hashtext('fay_code:' || p_identity));
    throttled := (SELECT count(*) FROM public.sign_in_codes c WHERE c.identity_id = p_identity
        AND c.code IS NOT NULL AND c.created_at > clock_timestamp() - interval '1 hour') >= 5;
    UPDATE public.sign_in_codes SET expires_at = clock_timestamp()
        WHERE identity_id = p_identity AND purpose = p_purpose AND expires_at > clock_timestamp();
    INSERT INTO public.sign_in_codes(challenge, identity_id, purpose, code)
        VALUES (p_challenge, p_identity, p_purpose, CASE WHEN throttled THEN NULL ELSE p_code END);
    RETURN CASE WHEN throttled THEN 'throttled' ELSE 'sent' END;
END $$;

-- Checks an entered code, or a backup code when p_backup is given (sign-in
-- only). Returns ok, wrong or expired, and the identity when the challenge
-- was live. Five wrong tries end the challenge. A used backup code is spent.
CREATE FUNCTION fay_code_check(p_challenge bytea, p_purpose text, p_code bytea, p_backup bytea)
RETURNS TABLE(status text, identity_id uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    c public.sign_in_codes;
    ok boolean;
BEGIN
    SELECT * INTO c FROM public.sign_in_codes s WHERE s.challenge = p_challenge AND s.purpose = p_purpose
        AND s.expires_at > clock_timestamp() FOR UPDATE;
    IF NOT FOUND THEN
        RETURN QUERY SELECT 'expired'::text, NULL::uuid;
        RETURN;
    END IF;
    IF p_backup IS NOT NULL AND p_purpose = 'signin' THEN
        UPDATE public.backup_codes b SET used_at = clock_timestamp()
            WHERE b.identity_id = c.identity_id AND b.digest = p_backup AND b.used_at IS NULL;
        ok := FOUND;
    ELSE
        ok := c.code IS NOT NULL AND c.code = p_code;
    END IF;
    IF ok THEN
        -- Kept until cleanup so it still counts toward the hourly limit.
        UPDATE public.sign_in_codes s SET expires_at = clock_timestamp() WHERE s.challenge = p_challenge;
        RETURN QUERY SELECT 'ok'::text, c.identity_id;
        RETURN;
    END IF;
    UPDATE public.sign_in_codes s SET tries = s.tries + 1,
        expires_at = CASE WHEN s.tries + 1 >= 5 THEN clock_timestamp() ELSE s.expires_at END
        WHERE s.challenge = p_challenge;
    RETURN QUERY SELECT 'wrong'::text, c.identity_id;
END $$;

-- Turns two-step sign-in on, or keeps it on, with a new set of backup codes.
CREATE FUNCTION fay_two_factor_on(p_identity uuid, p_codes bytea[]) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.identities SET two_factor_at = coalesce(two_factor_at, clock_timestamp())
        WHERE identity_id = p_identity;
    DELETE FROM public.backup_codes WHERE identity_id = p_identity;
    INSERT INTO public.backup_codes(identity_id, digest) SELECT p_identity, d FROM unnest(p_codes) d;
$$;

-- Turns it off and forgets the backup codes and waiting codes.
CREATE FUNCTION fay_two_factor_off(p_identity uuid) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.identities SET two_factor_at = NULL WHERE identity_id = p_identity;
    DELETE FROM public.backup_codes WHERE identity_id = p_identity;
    DELETE FROM public.sign_in_codes WHERE identity_id = p_identity;
$$;

-- A tenant admin's reset. Only for people who sign in to that tenant alone,
-- since turning it off weakens every account they open. Returns reset or
-- elsewhere.
CREATE FUNCTION fay_two_factor_reset(p_tenant uuid, p_identity uuid) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF p_tenant IS DISTINCT FROM nullif(current_setting('fay.tenant', true), '')::uuid
        OR NOT EXISTS(SELECT 1 FROM public.api_keys k WHERE k.tenant_id = p_tenant
            AND k.identity_id = p_identity AND k.revoked_at IS NULL) THEN
        RETURN 'unknown';
    END IF;
    IF EXISTS(SELECT 1 FROM public.platform_keys p WHERE p.identity_id = p_identity AND p.revoked_at IS NULL)
        OR EXISTS(SELECT 1 FROM public.api_keys k WHERE k.identity_id = p_identity
            AND k.tenant_id <> p_tenant AND k.revoked_at IS NULL) THEN
        RETURN 'elsewhere';
    END IF;
    PERFORM public.fay_two_factor_off(p_identity);
    RETURN 'reset';
END $$;

-- The tenant's people now say whether two-step sign-in is on.
CREATE OR REPLACE FUNCTION fay_tenant_members(p_tenant uuid) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(m ORDER BY m->>'email'), '[]') FROM (
        SELECT jsonb_build_object('identity_id', i.identity_id, 'email', i.email,
            'recovery_email', i.recovery_email, 'password_set', i.password_hash IS NOT NULL,
            'two_factor', i.two_factor_at IS NOT NULL,
            'last_sign_in_at', i.last_sign_in_at,
            'admin', bool_or(k.scope = 'admin'),
            'mailbox_id', (array_agg(k.mailbox_id) FILTER (WHERE k.mailbox_id IS NOT NULL))[1],
            'key_ids', jsonb_agg(k.key_id), 'added_at', min(k.created_at)) m
        FROM public.api_keys k JOIN public.identities i USING (identity_id)
        WHERE k.tenant_id = p_tenant AND k.revoked_at IS NULL
            AND p_tenant = nullif(current_setting('fay.tenant', true), '')::uuid
        GROUP BY i.identity_id) people
$$;

CREATE OR REPLACE FUNCTION fay_identities() RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(jsonb_build_object('identity_id', identity_id, 'email', email,
        'password_set', password_hash IS NOT NULL, 'two_factor', two_factor_at IS NOT NULL,
        'last_sign_in_at', last_sign_in_at) ORDER BY email), '[]')
    FROM public.identities
$$;

DO $$
DECLARE fn text;
BEGIN
    FOREACH fn IN ARRAY ARRAY['fay_two_factor(uuid)','fay_code_start(uuid,text,bytea,bytea)',
        'fay_code_check(bytea,text,bytea,bytea)','fay_two_factor_on(uuid,bytea[])','fay_two_factor_off(uuid)',
        'fay_two_factor_reset(uuid,uuid)']
    LOOP
        EXECUTE format('REVOKE ALL ON FUNCTION %s FROM PUBLIC', fn);
    END LOOP;
END $$;
