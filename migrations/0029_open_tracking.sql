-- Phase 29: open tracking, per mailbox and off by default. A tracked send's
-- HTML carries one small image from this server. Only times and a count are
-- kept: no address, user agent or location of whoever loaded it.

ALTER TABLE mailboxes ADD COLUMN track_opens boolean NOT NULL DEFAULT false;

-- The image's signed URL, set when the send is queued if the mailbox had
-- tracking on, the send did not turn it off, it has HTML, and it goes outside
-- the account. The send worker adds it to the copy it relays, never to the
-- Sent folder's copy.
ALTER TABLE sends ADD COLUMN open_image text CHECK (length(open_image) <= 400),
    ADD COLUMN opened_at timestamptz,
    ADD COLUMN last_opened_at timestamptz,
    ADD COLUMN opens integer NOT NULL DEFAULT 0 CHECK (opens BETWEEN 0 AND 1000);

-- Called by the image endpoint after it checked the token's signature. The
-- first open announces the send like a delivery event does.
CREATE FUNCTION fay_send_opened(p_send uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    v_tenant uuid;
    v_first boolean;
BEGIN
    UPDATE public.sends SET opens=least(opens+1, 1000), opened_at=coalesce(opened_at, clock_timestamp()),
        last_opened_at=clock_timestamp()
    WHERE send_id=p_send AND open_image IS NOT NULL
    RETURNING tenant_id, opens=1 INTO v_tenant, v_first;
    IF v_first THEN
        PERFORM public.fay_announce_send(v_tenant, p_send);
    END IF;
END $$;

REVOKE ALL ON FUNCTION fay_send_opened(uuid) FROM PUBLIC;
