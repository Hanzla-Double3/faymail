-- Hosted sign-up now chooses a password, and sign-in links by email are
-- gone. Owners who signed up before get an identity and a bound admin key,
-- with no password yet: "Forgot password?" emails them a link to choose one.
INSERT INTO identities(email)
SELECT DISTINCT lower(owner_email) FROM tenants
WHERE owner_email IS NOT NULL AND deleting_at IS NULL
ON CONFLICT (email) DO NOTHING;

INSERT INTO api_keys(tenant_id, scope, prefix, digest, identity_id)
SELECT t.tenant_id, 'admin', 'sign-in',
    sha256(convert_to(gen_random_uuid()::text || gen_random_uuid()::text, 'UTF8')), i.identity_id
FROM tenants t JOIN identities i ON i.email = lower(t.owner_email)
WHERE t.deleting_at IS NULL AND NOT EXISTS (
    SELECT 1 FROM api_keys k WHERE k.tenant_id = t.tenant_id AND k.identity_id = i.identity_id
        AND k.scope = 'admin' AND k.revoked_at IS NULL);

-- The address a sign-up link confirms, and whether it already signs in with
-- a password (then sign-up asks for that password instead of a new one).
CREATE FUNCTION fay_signup_link(p_token bytea) RETURNS TABLE(email text, has_password boolean)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT e.email, coalesce((SELECT i.password_hash IS NOT NULL FROM public.identities i WHERE i.email = e.email), false)
    FROM public.email_tokens e
    WHERE e.digest = p_token AND e.purpose = 'signup' AND e.used_at IS NULL AND e.expires_at > clock_timestamp()
$$;

-- The identity a new account's owner signs in with. A new identity, or one
-- without a password yet, takes p_hash; an existing password is kept (the
-- caller checked it). Returns the identity.
CREATE FUNCTION fay_owner_identity(p_email text, p_hash text) RETURNS uuid
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    id uuid;
BEGIN
    INSERT INTO public.identities(email) VALUES (p_email) ON CONFLICT (email) DO NOTHING;
    UPDATE public.identities SET
        password_hash = coalesce(password_hash, p_hash),
        password_set_at = CASE WHEN password_hash IS NULL AND p_hash IS NOT NULL THEN clock_timestamp() ELSE password_set_at END,
        last_sign_in_at = clock_timestamp()
    WHERE email = p_email RETURNING identity_id INTO id;
    RETURN id;
END $$;

REVOKE ALL ON FUNCTION fay_signup_link(bytea) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_owner_identity(text, text) FROM PUBLIC;
