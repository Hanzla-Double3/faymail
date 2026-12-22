-- Phase 33: scheduled sends. A send with send_at waits in the queue until
-- then: next_attempt_at starts at that time, so the claim function, and an
-- older worker after a rollback, need no change. A queued send can be cancelled.

ALTER TABLE sends ADD COLUMN send_at timestamptz;

ALTER TABLE sends DROP CONSTRAINT sends_status_check;
ALTER TABLE sends ADD CONSTRAINT sends_status_check
    CHECK (status IN ('queued','submitting','accepted','failed','unknown','cancelled')) NOT VALID;
ALTER TABLE sends VALIDATE CONSTRAINT sends_status_check;
-- A cancelled send drops its content like any final outcome. The original
-- check has a generated name, so find it by what it says.
DO $$
DECLARE name text;
BEGIN
    SELECT conname INTO STRICT name FROM pg_constraint WHERE conrelid='public.sends'::regclass
        AND contype='c' AND pg_get_constraintdef(oid) LIKE '%content IS NOT NULL%accepted%';
    EXECUTE format('ALTER TABLE public.sends DROP CONSTRAINT %I', name);
END $$;
ALTER TABLE sends ADD CONSTRAINT sends_content_check
    CHECK (content IS NOT NULL OR status IN ('accepted','failed','cancelled')) NOT VALID;
ALTER TABLE sends VALIDATE CONSTRAINT sends_content_check;

DROP TRIGGER send_changed ON sends;
CREATE TRIGGER send_changed AFTER UPDATE ON sends FOR EACH ROW
    WHEN (NEW.status IS DISTINCT FROM OLD.status AND NEW.status IN ('accepted','failed','unknown','cancelled'))
    EXECUTE FUNCTION fay_send_changed();

-- As in 0017, but a scheduled send counts from when it was due. Otherwise mail
-- scheduled more than a week ahead would escape the bounce and complaint
-- holds. Sends are scheduled at most 30 days ahead, which bounds the index scan.
CREATE OR REPLACE FUNCTION fay_sending_stats(p_tenant uuid, p_since timestamptz)
RETURNS TABLE(recipients bigint, bounces bigint, complaints bigint)
LANGUAGE sql STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT
        (SELECT coalesce(sum(cardinality(s.recipients) + cardinality(s.bcc)), 0)::bigint FROM public.sends s
            WHERE s.tenant_id = p_tenant AND s.created_at >= p_since - interval '31 days'
            AND greatest(s.created_at, s.send_at) >= p_since AND s.status IN ('accepted', 'unknown')),
        (SELECT count(DISTINCT (e.send_id, e.recipient)) FROM public.send_events e
            JOIN public.sends s ON s.tenant_id = e.tenant_id AND s.send_id = e.send_id
            WHERE e.tenant_id = p_tenant AND greatest(s.created_at, s.send_at) >= p_since
            AND e.kind = 'bounced' AND e.reason->>'type' = 'permanent'),
        (SELECT count(DISTINCT (e.send_id, e.recipient)) FROM public.send_events e
            JOIN public.sends s ON s.tenant_id = e.tenant_id AND s.send_id = e.send_id
            WHERE e.tenant_id = p_tenant AND greatest(s.created_at, s.send_at) >= p_since
            AND e.kind = 'complained' AND coalesce(e.reason->>'type', '') <> 'not-spam')
$$;
