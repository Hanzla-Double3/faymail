-- Phase 35: the operator's overview. Sends, delivery reports and notifications
-- are counted from their own rows. Failed sign-ins and the state of the queue
-- leave no rows, so a small table keeps one number for each per UTC day.

CREATE TABLE daily_counts (
    day date NOT NULL,
    -- signin.*: failures that day. queue.*: the day's peak.
    name text NOT NULL CHECK (name IN ('signin.web','signin.imap','signin.smtp','queue.depth','queue.age')),
    n bigint NOT NULL CHECK (n >= 0),
    PRIMARY KEY (day, name)
);
-- Sealed like the platform tables: no privileges and no policy.
ALTER TABLE daily_counts ENABLE ROW LEVEL SECURITY;

CREATE FUNCTION fay_count_signins(p_service text, p_failures bigint) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    INSERT INTO public.daily_counts AS c (day, name, n)
    VALUES ((clock_timestamp() AT TIME ZONE 'UTC')::date, 'signin.' || p_service, p_failures)
    ON CONFLICT (day, name) DO UPDATE SET n = c.n + excluded.n
$$;
REVOKE ALL ON FUNCTION fay_count_signins(text, bigint) FROM PUBLIC;

-- Mail that is due but has not left: how many messages, and since when the
-- oldest waits. A scheduled send is due from its send_at.
CREATE FUNCTION fay_queue(OUT due bigint, OUT oldest timestamptz)
LANGUAGE sql STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT count(*), min(greatest(created_at, send_at)) FROM public.sends
    WHERE status IN ('queued', 'submitting') AND greatest(created_at, send_at) <= clock_timestamp()
$$;
REVOKE ALL ON FUNCTION fay_queue() FROM PUBLIC;

-- Numbers across every account for the days p_from to p_to, in UTC. Account
-- names are the only text. A send counts on the day it was due, a cancelled
-- one on the day it was cancelled, a report or a given-up notification on the
-- day it happened. Queue and sign-in numbers are null before recording began.
CREATE FUNCTION fay_platform_overview(p_from date, p_to date) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    WITH span AS (
        SELECT p_from::timestamp AT TIME ZONE 'UTC' AS lo, (p_to + 1)::timestamp AT TIME ZONE 'UTC' AS hi
    ), sent AS (
        SELECT (at AT TIME ZONE 'UTC')::date AS day, state, count(*) AS n FROM (
            SELECT CASE s.status WHEN 'cancelled' THEN s.updated_at ELSE greatest(s.created_at, s.send_at) END AS at,
                CASE WHEN s.status IN ('queued', 'submitting') THEN 'waiting' ELSE s.status END AS state
            -- Sends are scheduled at most 30 days ahead.
            FROM public.sends s, span WHERE s.created_at >= lo - interval '31 days' AND s.created_at < hi
        ) s, span WHERE at >= lo AND at < hi GROUP BY 1, 2
    ), reports AS (
        SELECT (e.occurred_at AT TIME ZONE 'UTC')::date AS day,
            count(DISTINCT (e.send_id, e.recipient)) FILTER (WHERE e.kind = 'bounced' AND e.reason->>'type' = 'permanent') AS bounces,
            count(DISTINCT (e.send_id, e.recipient)) FILTER (WHERE e.kind = 'complained'
                AND coalesce(e.reason->>'type', '') <> 'not-spam') AS complaints
        FROM public.send_events e, span
        WHERE e.kind IN ('bounced', 'complained') AND e.occurred_at >= lo AND e.occurred_at < hi GROUP BY 1
    ), gave_up AS (
        SELECT (j.updated_at AT TIME ZONE 'UTC')::date AS day,
            count(*) FILTER (WHERE j.kind = 'push') AS push, count(*) FILTER (WHERE j.kind = 'webhook') AS webhook
        FROM public.notification_jobs j, span
        WHERE j.status = 'exhausted' AND j.updated_at >= lo AND j.updated_at < hi GROUP BY 1
    ), began AS (
        SELECT min(day) AS day FROM public.daily_counts
    ), counted AS (
        SELECT day, jsonb_object_agg(name, n) AS c FROM public.daily_counts WHERE day BETWEEN p_from AND p_to GROUP BY day
    )
    SELECT jsonb_build_object(
        'from', p_from, 'to', p_to, 'recording_since', (SELECT day FROM began),
        'now', (SELECT jsonb_build_object('due', q.due,
            'oldest_due_seconds', floor(extract(epoch FROM clock_timestamp() - q.oldest))::bigint,
            'scheduled', (SELECT count(*) FROM public.sends WHERE status = 'queued' AND send_at > clock_timestamp()),
            'unknown', (SELECT count(*) FROM public.sends WHERE status = 'unknown')) FROM public.fay_queue() q),
        'days', (SELECT jsonb_agg(jsonb_build_object(
            'day', d.day,
            'sends', jsonb_build_object('accepted', 0, 'failed', 0, 'cancelled', 0, 'unknown', 0, 'waiting', 0)
                || coalesce((SELECT jsonb_object_agg(state, n) FROM sent WHERE sent.day = d.day), '{}'),
            'hard_bounces', coalesce(r.bounces, 0), 'complaints', coalesce(r.complaints, 0),
            'failed_notifications', jsonb_build_object('push', coalesce(g.push, 0), 'webhook', coalesce(g.webhook, 0)),
            'queue_peak', (c.c->'queue.depth')::bigint, 'queue_peak_seconds', (c.c->'queue.age')::bigint,
            'failed_signins', CASE WHEN d.day >= began.day AND d.day <= (clock_timestamp() AT TIME ZONE 'UTC')::date THEN
                jsonb_build_object('web', coalesce((c.c->'signin.web')::bigint, 0),
                    'imap', coalesce((c.c->'signin.imap')::bigint, 0), 'smtp', coalesce((c.c->'signin.smtp')::bigint, 0)) END
            ) ORDER BY d.day)
            FROM (SELECT p_from + i AS day FROM generate_series(0, p_to - p_from) i) d CROSS JOIN began
            LEFT JOIN reports r ON r.day = d.day LEFT JOIN gave_up g ON g.day = d.day LEFT JOIN counted c ON c.day = d.day),
        'storage', (SELECT jsonb_build_object('accounts', count(*), 'used_bytes', coalesce(sum(t.used_bytes), 0),
            'largest', (SELECT coalesce(jsonb_agg(x), '[]') FROM (SELECT tenant_id, name, used_bytes, quota_bytes
                FROM public.tenants WHERE deleting_at IS NULL ORDER BY used_bytes DESC, name LIMIT 10) x))
            FROM public.tenants t WHERE t.deleting_at IS NULL))
$$;
REVOKE ALL ON FUNCTION fay_platform_overview(date, date) FROM PUBLIC;
