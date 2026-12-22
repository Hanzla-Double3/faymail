-- Phase 32: aliases and catch-all. An alias is another address that delivers
-- to a mailbox. A domain's catch-all mailbox takes mail for any address at the
-- domain that has no mailbox or alias. Neither counts toward plan limits.

CREATE TABLE aliases (
    tenant_id uuid NOT NULL,
    alias_id uuid NOT NULL DEFAULT gen_random_uuid(),
    domain text NOT NULL,
    address text UNIQUE NOT NULL CHECK (split_part(address, '@', 2) = domain),
    mailbox_id uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, alias_id),
    FOREIGN KEY (tenant_id, domain) REFERENCES domains ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes ON DELETE CASCADE
);
CREATE INDEX aliases_mailbox ON aliases(tenant_id, mailbox_id);
ALTER TABLE aliases ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON aliases USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- Off (null) by default. Catch-all mail is mostly spam.
ALTER TABLE domains ADD COLUMN catch_all uuid,
    ADD FOREIGN KEY (tenant_id, catch_all) REFERENCES mailboxes ON DELETE SET NULL (catch_all);

-- A mailbox and an alias never share an address, in any account. Row-level
-- security hides other accounts' rows, so the check runs as the owner, and the
-- lock makes two inserts of the same address take turns.
CREATE FUNCTION fay_address_free() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended('fay address ' || NEW.address, 0));
    IF (TG_TABLE_NAME = 'mailboxes' AND EXISTS (SELECT 1 FROM public.aliases WHERE address = NEW.address))
        OR (TG_TABLE_NAME = 'aliases' AND EXISTS (SELECT 1 FROM public.mailboxes WHERE address = NEW.address)) THEN
        RAISE unique_violation USING MESSAGE = 'address in use', CONSTRAINT = 'address_free';
    END IF;
    RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION fay_address_free() FROM PUBLIC;
CREATE TRIGGER address_free BEFORE INSERT OR UPDATE OF address ON mailboxes
    FOR EACH ROW EXECUTE FUNCTION fay_address_free();
CREATE TRIGGER address_free BEFORE INSERT OR UPDATE OF address ON aliases
    FOR EACH ROW EXECUTE FUNCTION fay_address_free();

-- The mailbox for an envelope address: its own mailbox, then an alias, then
-- the domain's catch-all. An address that has a mailbox never falls through
-- to the catch-all, so send-only addresses stay without mail.
CREATE OR REPLACE FUNCTION fay_route(recipient text) RETURNS TABLE(tenant_id uuid,mailbox_id uuid)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT tenant_id, mailbox_id FROM (SELECT * FROM (
        SELECT 1 AS rank, m.tenant_id, m.mailbox_id, m.receives FROM public.mailboxes m
          JOIN public.domains d USING (tenant_id, domain)
          WHERE m.address = recipient AND d.verified_at IS NOT NULL
        UNION ALL
        SELECT 2, a.tenant_id, a.mailbox_id, m.receives FROM public.aliases a
          JOIN public.domains d USING (tenant_id, domain)
          JOIN public.mailboxes m USING (tenant_id, mailbox_id)
          WHERE a.address = recipient AND d.verified_at IS NOT NULL
        UNION ALL
        SELECT 3, d.tenant_id, d.catch_all, m.receives FROM public.domains d
          JOIN public.mailboxes m ON m.tenant_id = d.tenant_id AND m.mailbox_id = d.catch_all
          WHERE d.domain = split_part(recipient, '@', 2) AND d.verified_at IS NOT NULL
    ) r ORDER BY rank LIMIT 1) first WHERE receives
$$;
