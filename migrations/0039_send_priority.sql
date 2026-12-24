-- Urgent sends, such as sign-in codes, go before the account's other mail.
ALTER TABLE sends ADD COLUMN urgent boolean NOT NULL DEFAULT false;
CREATE INDEX sends_next ON sends(tenant_id, urgent DESC, next_attempt_at) WHERE status = 'queued';

-- The next send for a worker. An earlier release goes on with fay_claim_send,
-- which ignores urgent.
-- Accounts: the one with the fewest sends in progress goes first, so a long
-- queue or many urgent sends of one account never hold up another.
-- Within an account: urgent first, then the longest due. With more than two
-- slots, the last one is only for urgent sends: then the comparison below asks
-- the index for those alone instead of reading a long queue.
CREATE FUNCTION fay_claim_next(p_slots integer) RETURNS TABLE(tenant uuid, send uuid, lease uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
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
    RETURN QUERY UPDATE public.sends s SET status='submitting',attempts=s.attempts+1,data_at=NULL,
        lease_id=gen_random_uuid(),lease_expires_at=clock_timestamp()+interval '10 minutes',
        updated_at=clock_timestamp()
        WHERE (s.tenant_id,s.send_id)=(
            SELECT t.tenant_id,q.send_id FROM public.tenants t
            CROSS JOIN LATERAL (SELECT count(*) AS busy,count(*) FILTER (WHERE NOT b.urgent) AS normal
                FROM public.sends b WHERE b.status='submitting' AND b.tenant_id=t.tenant_id) r
            CROSS JOIN LATERAL (SELECT w.send_id,w.urgent,w.next_attempt_at FROM public.sends w
                WHERE w.tenant_id=t.tenant_id AND w.status='queued' AND w.next_attempt_at<=clock_timestamp()
                AND w.urgent>=(p_slots>2 AND r.normal>=p_slots-1)
                ORDER BY w.urgent DESC,w.next_attempt_at LIMIT 1) q
            WHERE t.send_held_at IS NULL AND r.busy<p_slots
            ORDER BY r.busy,q.urgent DESC,q.next_attempt_at LIMIT 1)
        -- It may have been cancelled a moment ago.
        AND s.status='queued'
        RETURNING s.tenant_id,s.send_id,s.lease_id;
END $$;
REVOKE ALL ON FUNCTION fay_claim_next(integer) FROM PUBLIC;
