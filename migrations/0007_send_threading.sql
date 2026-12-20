-- The Message-ID header that recipients see, with angle brackets. SES replaces
-- ours, so there it stays NULL until the first delivery event names the new one.
ALTER TABLE sends ADD COLUMN message_id text CHECK (length(message_id) <= 998);

-- Why a recipient bounced, complained or was refused: {"type","detail"}.
ALTER TABLE send_events ADD COLUMN reason jsonb;

-- Display name in From. Fixed for the life of a send key.
ALTER TABLE api_keys ADD COLUMN from_name text,
    ADD CHECK (from_name IS NULL OR (scope='mail:send' AND length(from_name) BETWEEN 1 AND 100));

-- Off by default, so existing receivers never get an event type they do not know.
ALTER TABLE webhook_endpoints ADD COLUMN send_events boolean NOT NULL DEFAULT false;

-- A job announces either a received message or a change to a send.
ALTER TABLE notification_jobs ALTER COLUMN email_id DROP NOT NULL,
    ADD COLUMN send_id uuid,
    ADD FOREIGN KEY (tenant_id,send_id) REFERENCES sends ON DELETE CASCADE,
    ADD CHECK ((email_id IS NULL) <> (send_id IS NULL)),
    ADD CHECK (send_id IS NULL OR kind='webhook');
CREATE INDEX notification_sends ON notification_jobs(tenant_id,send_id) WHERE send_id IS NOT NULL;

-- Jobs commit with the change they announce. Runs as the caller, or as the
-- owner inside fay_claim_send, so the tenant is always named explicitly.
CREATE FUNCTION fay_announce_send(tenant uuid,send uuid) RETURNS void
LANGUAGE sql SET search_path = pg_catalog, public, pg_temp AS $$
    INSERT INTO public.notification_jobs(tenant_id,mailbox_id,send_id,event_id,kind,destination)
    SELECT s.tenant_id,s.mailbox_id,s.send_id,gen_random_uuid(),'webhook',w.version
    FROM public.sends s JOIN public.mailboxes m USING(tenant_id,mailbox_id)
    JOIN public.webhook_endpoints w USING(tenant_id,mailbox_id)
    WHERE s.tenant_id=tenant AND s.send_id=send AND m.notify_mode='webhook' AND w.send_events
$$;

CREATE FUNCTION fay_send_changed() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    PERFORM public.fay_announce_send(NEW.tenant_id,NEW.send_id);
    RETURN NULL;
END $$;
CREATE TRIGGER send_changed AFTER UPDATE ON sends FOR EACH ROW
    WHEN (NEW.status IS DISTINCT FROM OLD.status AND NEW.status IN ('accepted','failed','unknown'))
    EXECUTE FUNCTION fay_send_changed();

-- One provider event can name many recipients. Announce it once.
CREATE FUNCTION fay_send_reported() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    PERFORM public.fay_announce_send(r.tenant_id,r.send_id)
        FROM (SELECT DISTINCT tenant_id,send_id FROM reported) r;
    RETURN NULL;
END $$;
CREATE TRIGGER send_reported AFTER INSERT ON send_events REFERENCING NEW TABLE AS reported
    FOR EACH STATEMENT EXECUTE FUNCTION fay_send_reported();
