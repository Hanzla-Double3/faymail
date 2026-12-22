-- Phase 31: one-click unsubscribe (RFC 8058) for bulk mail. A send that asks
-- for it carries a signed link for its one recipient. Using the link adds an
-- 'unsubscribed' suppression, which stops later bulk mail from the account to
-- that address. Mail sent without an unsubscribe link, such as receipts and
-- sign-in codes, still goes out.

ALTER TABLE suppressions DROP CONSTRAINT suppressions_reason_check,
    ADD CONSTRAINT suppressions_reason_check CHECK (reason IN ('bounced','complained','manual','unsubscribed'));

-- The link, set when the send was queued with "unsubscribe": true.
ALTER TABLE sends ADD COLUMN unsubscribe text CHECK (length(unsubscribe) <= 400);

-- Called by the unsubscribe page after it checked the link's signature.
-- Returns the sender's address, or null for a send that has no link.
CREATE FUNCTION fay_unsubscribe(p_send uuid, p_apply boolean) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    v_tenant uuid;
    v_to text;
    v_from text;
BEGIN
    SELECT s.tenant_id, lower(s.recipients[1]), m.address INTO v_tenant, v_to, v_from
    FROM public.sends s JOIN public.mailboxes m USING (tenant_id, mailbox_id)
    WHERE s.send_id = p_send AND s.unsubscribe IS NOT NULL AND cardinality(s.recipients) = 1;
    IF v_tenant IS NULL OR NOT p_apply THEN
        RETURN v_from;
    END IF;
    INSERT INTO public.suppressions(tenant_id, address, reason) VALUES (v_tenant, v_to, 'unsubscribed')
    ON CONFLICT DO NOTHING;
    IF FOUND THEN
        INSERT INTO public.audit_events(tenant_id, actor, action, subject)
        VALUES (v_tenant, NULL, 'suppression.unsubscribed', v_to);
    END IF;
    RETURN v_from;
END $$;

REVOKE ALL ON FUNCTION fay_unsubscribe(uuid, boolean) FROM PUBLIC;
