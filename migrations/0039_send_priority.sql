-- Urgent sends, such as sign-in codes, go before the account's other mail.
ALTER TABLE sends ADD COLUMN urgent boolean NOT NULL DEFAULT false,
    -- Text and files, or the message a forward sends. 0 in sends queued by an
    -- earlier release.
    ADD COLUMN size_bytes integer NOT NULL DEFAULT 0;
CREATE INDEX sends_next ON sends(tenant_id, urgent DESC, next_attempt_at) WHERE status = 'queued';

-- The next send for a worker. An earlier release goes on with fay_claim_send,
-- which ignores urgent and size.
-- Accounts: the one with the fewest sends in progress goes first, so a long
-- queue or many urgent sends of one account never hold up another.
-- Within an account: urgent first, then the longest due. With more than two
-- slots, the last one is only for urgent sends: then the comparison below asks
-- the index for those alone instead of reading a long queue.
-- Size: when the next send has more than p_room bytes, it stays first in line
-- and only sends of up to p_small go meanwhile. So room is made for it.
CREATE FUNCTION fay_claim_next(p_slots integer, p_room bigint, p_small bigint)
RETURNS TABLE(tenant uuid, send uuid, lease uuid, size bigint)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    most bigint;
    pick record;
BEGIN
    -- One claim at a time, or two workers could take the same last slot.
    PERFORM pg_advisory_xact_lock(hashtextextended('fay claim send', 0));
    -- A worker died. Requeue only when the message cannot have left it.
    UPDATE public.sends s SET
        status=CASE WHEN data_at IS NULL THEN 'queued'
            WHEN EXISTS(SELECT 1 FROM public.send_events e WHERE e.tenant_id=s.tenant_id AND e.send_id=s.send_id)
            THEN 'accepted' ELSE 'unknown' END,
        error=CASE WHEN data_at IS NULL THEN 'worker_interrupted' ELSE 'response_lost' END,
        content=CASE WHEN data_at IS NOT NULL AND EXISTS(SELECT 1 FROM public.send_events e
            WHERE e.tenant_id=s.tenant_id AND e.send_id=s.send_id) THEN NULL ELSE content END,
        lease_id=NULL,lease_expires_at=NULL,updated_at=clock_timestamp()
        WHERE status='submitting' AND lease_expires_at<clock_timestamp();
    FOREACH most IN ARRAY ARRAY[9223372036854775807, p_small] LOOP
        SELECT t.tenant_id, q.send_id, q.bytes INTO pick FROM public.tenants t
        CROSS JOIN LATERAL (SELECT count(*) AS busy, count(*) FILTER (WHERE NOT b.urgent) AS normal
            FROM public.sends b WHERE b.status='submitting' AND b.tenant_id=t.tenant_id) r
        CROSS JOIN LATERAL (SELECT w.send_id, w.urgent, w.next_attempt_at, z.bytes FROM public.sends w
            CROSS JOIN LATERAL (SELECT CASE WHEN w.size_bytes>0 THEN w.size_bytes
                WHEN w.forward_target IS NOT NULL THEN 20971520 ELSE w.attachment_bytes END::bigint AS bytes) z
            WHERE w.tenant_id=t.tenant_id AND w.status='queued' AND w.next_attempt_at<=clock_timestamp()
            AND w.urgent>=(p_slots>2 AND r.normal>=p_slots-1) AND z.bytes<=most
            ORDER BY w.urgent DESC, w.next_attempt_at LIMIT 1) q
        WHERE t.send_held_at IS NULL AND r.busy<p_slots
        ORDER BY r.busy, q.urgent DESC, q.next_attempt_at LIMIT 1;
        IF NOT FOUND THEN RETURN; END IF;
        EXIT WHEN pick.bytes<=greatest(p_room, p_small);
    END LOOP;
    -- It may have been cancelled a moment ago.
    RETURN QUERY UPDATE public.sends s SET status='submitting',attempts=s.attempts+1,data_at=NULL,
        lease_id=gen_random_uuid(),lease_expires_at=clock_timestamp()+interval '10 minutes',
        updated_at=clock_timestamp()
        WHERE s.tenant_id=pick.tenant_id AND s.send_id=pick.send_id AND s.status='queued'
        RETURNING s.tenant_id,s.send_id,s.lease_id,pick.bytes;
END $$;
REVOKE ALL ON FUNCTION fay_claim_next(integer, bigint, bigint) FROM PUBLIC;
