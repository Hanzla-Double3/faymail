-- Send-only addresses send through the relay but never receive. They are
-- left out of the recipient table, so the edge refuses mail for them.
ALTER TABLE mailboxes ADD COLUMN receives boolean NOT NULL DEFAULT true;

CREATE OR REPLACE FUNCTION fay_route(recipient text) RETURNS TABLE(tenant_id uuid,mailbox_id uuid)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT m.tenant_id,m.mailbox_id FROM public.mailboxes m
      JOIN public.domains d USING(tenant_id,domain)
      WHERE m.address=recipient AND d.verified_at IS NOT NULL AND m.receives
$$;
