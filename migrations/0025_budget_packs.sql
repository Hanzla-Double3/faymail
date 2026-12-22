-- Budget packs: an account on a paid plan may let FayMail add a pack of
-- recipients or storage when it reaches a limit, instead of refusing, up to a
-- monthly cap its owner chose. FayMail never charges: it records each pack and
-- the operator's billing system reads them. Off until the operator turns it on.

ALTER TABLE platform_settings
    ADD COLUMN packs_enabled boolean NOT NULL DEFAULT false,
    ADD COLUMN pack_recipients integer NOT NULL DEFAULT 1000 CHECK (pack_recipients BETWEEN 1 AND 10000000),
    ADD COLUMN pack_recipients_price text CHECK (length(pack_recipients_price) BETWEEN 1 AND 40),
    ADD COLUMN pack_storage_bytes bigint NOT NULL DEFAULT 1073741824
        CHECK (pack_storage_bytes BETWEEN 1048576 AND 1099511627776),
    ADD COLUMN pack_storage_price text CHECK (length(pack_storage_price) BETWEEN 1 AND 40),
    -- Who in an account may turn packs on or change the cap: its owner, or any admin.
    ADD COLUMN packs_role text NOT NULL DEFAULT 'owner' CHECK (packs_role IN ('owner', 'admin')),
    -- Added below the consent sentence, for example where the terms are.
    ADD COLUMN packs_note text CHECK (length(packs_note) <= 300);

ALTER TABLE tenants
    -- Packs a month, of either kind. NULL: packs are off for this account.
    ADD COLUMN budget_cap smallint CHECK (budget_cap BETWEEN 1 AND 100),
    -- Who last turned packs on or changed the cap, when, and the exact text they agreed to.
    ADD COLUMN budget_by text CHECK (length(budget_by) <= 320),
    ADD COLUMN budget_at timestamptz,
    ADD COLUMN budget_consent text CHECK (length(budget_consent) <= 1200),
    -- The month the counters below are for.
    ADD COLUMN pack_month date,
    ADD COLUMN pack_count smallint NOT NULL DEFAULT 0,
    ADD COLUMN pack_recipients integer NOT NULL DEFAULT 0,
    -- Storage from packs. It counts on top of quota_bytes and renews monthly while needed.
    ADD COLUMN pack_bytes bigint NOT NULL DEFAULT 0,
    -- Owner notices: the last summary of new packs, and the months the cap was
    -- reached or storage packs ran out, with whether that was told.
    ADD COLUMN packs_noticed_at timestamptz,
    ADD COLUMN cap_hit_month date,
    ADD COLUMN cap_noticed_month date,
    ADD COLUMN storage_lapsed_month date,
    ADD COLUMN lapsed_noticed_month date;

CREATE TABLE budget_packs (
    pack_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id uuid NOT NULL REFERENCES tenants ON DELETE CASCADE,
    month date NOT NULL,
    kind text NOT NULL CHECK (kind IN ('recipients', 'storage')),
    amount bigint NOT NULL CHECK (amount > 0),
    -- The operator's price label when the pack was added.
    price text,
    -- A storage pack carried into a new month because the space is still used.
    renewed boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX budget_packs_month ON budget_packs(month, tenant_id);
CREATE INDEX budget_packs_tenant ON budget_packs(tenant_id, created_at);
ALTER TABLE budget_packs ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON budget_packs USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- Whether packs apply to an account now: switched on by the operator, a paid
-- plan, a cap chosen, and not being deleted.
CREATE FUNCTION fay_packs_apply(t public.tenants, s public.platform_settings) RETURNS boolean
LANGUAGE sql IMMUTABLE AS $$
    SELECT s.packs_enabled AND t.plan = 'custom' AND t.budget_cap IS NOT NULL AND t.deleting_at IS NULL
$$;

-- Starts a new month for an account. Storage packs still needed carry over,
-- within the cap; the rest lapse and the account is over quota again, so new
-- mail is held as for any full account. Nothing is deleted. Caller holds the
-- tenant lock.
CREATE FUNCTION fay_pack_month(p_tenant uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    t public.tenants;
    s public.platform_settings;
    month date := date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date;
    needed bigint;
    keep integer := 0;
BEGIN
    SELECT * INTO STRICT t FROM public.tenants WHERE tenant_id = p_tenant;
    IF t.pack_month IS NOT DISTINCT FROM month THEN
        RETURN;
    END IF;
    SELECT * INTO STRICT s FROM public.platform_settings;
    IF t.pack_bytes > 0 THEN
        needed := greatest(t.used_bytes - t.quota_bytes, 0);
        IF public.fay_packs_apply(t, s) THEN
            keep := least(ceil(needed::numeric / s.pack_storage_bytes)::integer, t.budget_cap);
        END IF;
        IF keep > 0 THEN
            INSERT INTO public.budget_packs(tenant_id, month, kind, amount, price, renewed)
            SELECT p_tenant, month, 'storage', s.pack_storage_bytes, s.pack_storage_price, true FROM generate_series(1, keep);
        END IF;
        IF keep::bigint * s.pack_storage_bytes < needed THEN
            UPDATE public.tenants SET storage_lapsed_month = month WHERE tenant_id = p_tenant;
        END IF;
    END IF;
    UPDATE public.tenants SET pack_month = month, pack_count = keep, pack_recipients = 0,
        pack_bytes = keep::bigint * s.pack_storage_bytes
    WHERE tenant_id = p_tenant;
END $$;

-- Adds packs of one kind to cover `needed` more recipients or bytes. Returns
-- what was added: 0 when packs do not apply or the cap would be passed, in
-- which case the month is marked so the owner is told once. Caller holds the
-- tenant lock.
CREATE FUNCTION fay_add_packs(p_tenant uuid, p_kind text, p_needed bigint) RETURNS bigint
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    t public.tenants;
    s public.platform_settings;
    size bigint;
    n integer;
BEGIN
    PERFORM public.fay_pack_month(p_tenant);
    SELECT * INTO STRICT t FROM public.tenants WHERE tenant_id = p_tenant;
    SELECT * INTO STRICT s FROM public.platform_settings;
    IF p_needed <= 0 OR NOT public.fay_packs_apply(t, s) THEN
        RETURN 0;
    END IF;
    size := CASE p_kind WHEN 'recipients' THEN s.pack_recipients ELSE s.pack_storage_bytes END;
    n := ceil(p_needed::numeric / size)::integer;
    IF t.pack_count + n > t.budget_cap THEN
        UPDATE public.tenants SET cap_hit_month = t.pack_month WHERE tenant_id = p_tenant;
        RETURN 0;
    END IF;
    INSERT INTO public.budget_packs(tenant_id, month, kind, amount, price)
    SELECT p_tenant, t.pack_month, p_kind, size,
        CASE p_kind WHEN 'recipients' THEN s.pack_recipients_price ELSE s.pack_storage_price END
    FROM generate_series(1, n);
    -- The last pack the cap allows is also when the owner hears the cap is reached.
    UPDATE public.tenants SET pack_count = pack_count + n,
        cap_hit_month = CASE WHEN pack_count + n >= budget_cap THEN pack_month ELSE cap_hit_month END,
        pack_recipients = pack_recipients + CASE p_kind WHEN 'recipients' THEN n * size ELSE 0 END,
        pack_bytes = pack_bytes + CASE p_kind WHEN 'storage' THEN n * size ELSE 0 END
    WHERE tenant_id = p_tenant;
    RETURN n * size;
END $$;

-- Recipients packs added this month, for the monthly limit. Caller holds the tenant lock.
CREATE FUNCTION fay_pack_recipients(p_tenant uuid) RETURNS integer
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    PERFORM public.fay_pack_month(p_tenant);
    RETURN (SELECT pack_recipients FROM public.tenants WHERE tenant_id = p_tenant);
END $$;

-- As in 0002, counting storage packs, and adding one when the account is full.
CREATE OR REPLACE FUNCTION fay_promote(t uuid, m uuid, obj uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    available bigint;
    bytes bigint;
    cursor_id bigint;
BEGIN
    PERFORM 1 FROM tenants WHERE tenant_id=t FOR UPDATE;
    PERFORM public.fay_pack_month(t);
    SELECT quota_bytes+pack_bytes-used_bytes INTO STRICT available FROM tenants WHERE tenant_id=t;
    SELECT size_bytes INTO STRICT bytes FROM mail WHERE tenant_id=t AND mailbox_id=m
        AND object_id=obj AND state IN ('uploading','held') FOR UPDATE;
    -- A pack only for mail the mailbox itself has room for.
    IF available < bytes AND EXISTS (SELECT 1 FROM mailboxes WHERE tenant_id=t AND mailbox_id=m AND active
            AND (quota_bytes IS NULL OR quota_bytes-used_bytes>=bytes)) THEN
        available := available + public.fay_add_packs(t, 'storage', bytes - available);
    END IF;
    IF available < bytes THEN RETURN false; END IF;
    UPDATE mailboxes SET last_email_id=last_email_id+1, used_bytes=used_bytes+bytes
        WHERE tenant_id=t AND mailbox_id=m AND active
        AND (quota_bytes IS NULL OR quota_bytes-used_bytes>=bytes)
        RETURNING last_email_id INTO cursor_id;
    IF NOT FOUND THEN RETURN false; END IF;
    UPDATE tenants SET used_bytes=used_bytes+bytes WHERE tenant_id=t;
    UPDATE mail SET email_id=cursor_id,state='ready' WHERE tenant_id=t AND mailbox_id=m AND object_id=obj;
    INSERT INTO mail_events(tenant_id,mailbox_id,email_id) VALUES(t,m,cursor_id);
    RETURN true;
END $$;

-- What the account's Budget card needs.
CREATE FUNCTION fay_budget(p_tenant uuid) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT jsonb_build_object(
        'available', s.packs_enabled AND t.plan = 'custom',
        'role', s.packs_role, 'note', s.packs_note,
        'recipients', s.pack_recipients, 'recipients_price', s.pack_recipients_price,
        'storage_bytes', s.pack_storage_bytes, 'storage_price', s.pack_storage_price,
        'cap', t.budget_cap, 'by', t.budget_by, 'at', t.budget_at, 'consent', t.budget_consent,
        'owner_email', t.owner_email,
        'month', to_char(date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC'), 'YYYY-MM'),
        'used', CASE WHEN t.pack_month = date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date THEN t.pack_count ELSE 0 END)
    FROM public.tenants t, public.platform_settings s WHERE t.tenant_id = p_tenant
$$;

-- Turns packs on with a cap, changes the cap, or turns them off (NULL). Off
-- takes effect at once; packs already added stay for the month.
CREATE FUNCTION fay_budget_set(p_tenant uuid, p_cap smallint, p_by text, p_consent text) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF p_cap IS NOT NULL AND NOT EXISTS (SELECT 1 FROM public.tenants t, public.platform_settings s
            WHERE t.tenant_id = p_tenant AND s.packs_enabled AND t.plan = 'custom') THEN
        RAISE EXCEPTION 'packs unavailable' USING ERRCODE = 'check_violation';
    END IF;
    UPDATE public.tenants SET budget_cap = p_cap, budget_by = p_by, budget_at = clock_timestamp(),
        budget_consent = CASE WHEN p_cap IS NULL THEN budget_consent ELSE p_consent END
    WHERE tenant_id = p_tenant;
END $$;

-- What owners must be told: new packs (a daily summary), the cap reached,
-- and storage packs that ran out.
CREATE FUNCTION fay_pack_notices() RETURNS TABLE(tenant_id uuid, owner_email text, name text, kind text, details jsonb)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT t.tenant_id, t.owner_email, t.name, 'packs',
        jsonb_build_object('since', t.packs_noticed_at, 'packs', (SELECT jsonb_agg(jsonb_build_object(
            'kind', p.kind, 'amount', p.amount, 'price', p.price, 'renewed', p.renewed, 'at', p.created_at) ORDER BY p.pack_id)
            FROM public.budget_packs p WHERE p.tenant_id = t.tenant_id
                AND p.created_at > coalesce(t.packs_noticed_at, '-infinity')),
            'last', (SELECT max(p.created_at) FROM public.budget_packs p WHERE p.tenant_id = t.tenant_id),
            'stamp', (SELECT (extract(epoch FROM max(p.created_at)) * 1000000)::bigint
                FROM public.budget_packs p WHERE p.tenant_id = t.tenant_id),
            'used', t.pack_count, 'cap', t.budget_cap)
    FROM public.tenants t
    WHERE t.owner_email IS NOT NULL AND t.deleting_at IS NULL
        AND coalesce(t.packs_noticed_at, '-infinity') < clock_timestamp() - interval '1 day'
        AND EXISTS (SELECT 1 FROM public.budget_packs p WHERE p.tenant_id = t.tenant_id
            AND p.created_at > coalesce(t.packs_noticed_at, '-infinity'))
    UNION ALL
    SELECT t.tenant_id, t.owner_email, t.name, 'cap', jsonb_build_object('cap', t.budget_cap, 'month', to_char(t.cap_hit_month, 'YYYY-MM'))
    FROM public.tenants t
    WHERE t.owner_email IS NOT NULL AND t.deleting_at IS NULL
        AND t.cap_hit_month IS NOT NULL AND t.cap_hit_month IS DISTINCT FROM t.cap_noticed_month
    UNION ALL
    SELECT t.tenant_id, t.owner_email, t.name, 'lapsed',
        jsonb_build_object('quota_bytes', t.quota_bytes, 'pack_bytes', t.pack_bytes, 'used_bytes', t.used_bytes,
            'month', to_char(t.storage_lapsed_month, 'YYYY-MM'))
    FROM public.tenants t
    WHERE t.owner_email IS NOT NULL AND t.deleting_at IS NULL
        AND t.storage_lapsed_month IS NOT NULL AND t.storage_lapsed_month IS DISTINCT FROM t.lapsed_noticed_month
    LIMIT 100
$$;

CREATE FUNCTION fay_pack_noticed(p_tenant uuid, p_kind text, p_at timestamptz) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.tenants SET
        packs_noticed_at = CASE WHEN p_kind = 'packs' THEN p_at ELSE packs_noticed_at END,
        cap_noticed_month = CASE WHEN p_kind = 'cap' THEN cap_hit_month ELSE cap_noticed_month END,
        lapsed_noticed_month = CASE WHEN p_kind = 'lapsed' THEN storage_lapsed_month ELSE lapsed_noticed_month END
    WHERE tenant_id = p_tenant
$$;

-- Accounts whose month has turned with storage packs to renew or let lapse.
CREATE FUNCTION fay_pack_rollover() RETURNS integer
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    t uuid;
    n integer := 0;
BEGIN
    FOR t IN SELECT x.tenant_id FROM public.tenants x
        WHERE x.pack_month < date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date
            AND x.pack_bytes > 0 LIMIT 100
    LOOP
        PERFORM 1 FROM public.tenants WHERE tenant_id = t FOR UPDATE;
        PERFORM public.fay_pack_month(t);
        n := n + 1;
    END LOOP;
    RETURN n;
END $$;

-- For the operator's billing system: every pack of a month, or of one account.
CREATE FUNCTION fay_platform_packs(p_month date, p_tenant uuid) RETURNS jsonb
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT coalesce(jsonb_agg(jsonb_build_object('pack_id', p.pack_id, 'tenant_id', p.tenant_id, 'tenant', t.name,
        'month', to_char(p.month, 'YYYY-MM'), 'kind', p.kind, 'amount', p.amount, 'price', p.price,
        'renewed', p.renewed, 'created_at', p.created_at) ORDER BY p.pack_id), '[]')
    FROM public.budget_packs p JOIN public.tenants t USING (tenant_id)
    WHERE p.month = p_month AND (p_tenant IS NULL OR p.tenant_id = p_tenant)
$$;

-- As in 0017, plus the pack settings.
CREATE OR REPLACE FUNCTION fay_platform_configure(changes jsonb) RETURNS jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    cur public.platform_settings;
BEGIN
    SELECT * INTO STRICT cur FROM public.platform_settings FOR UPDATE;
    cur := jsonb_populate_record(cur, changes - 'singleton' - 'updated_at');
    cur.updated_at := clock_timestamp();
    UPDATE public.platform_settings SET (signups_open, trial_days, trial_quota_bytes, trial_daily_recipients,
        trial_mailboxes, trial_domains, free_enabled, free_quota_bytes, free_daily_recipients,
        free_mailboxes, free_domains, plans, plans_note, legal_links, trial_monthly_recipients,
        free_monthly_recipients, send_only_addresses, pause_grace_days, upgrade_url, delete_paused_days,
        hold_bounce_percent, hold_complaint_percent, hold_min_recipients, hold_min_complaints,
        ramp_days, ramp_daily_recipients, alert_email,
        packs_enabled, pack_recipients, pack_recipients_price, pack_storage_bytes, pack_storage_price,
        packs_role, packs_note,
        updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.plans, cur.plans_note,
        cur.legal_links, cur.trial_monthly_recipients, cur.free_monthly_recipients,
        cur.send_only_addresses, cur.pause_grace_days, cur.upgrade_url, cur.delete_paused_days,
        cur.hold_bounce_percent, cur.hold_complaint_percent, cur.hold_min_recipients, cur.hold_min_complaints,
        cur.ramp_days, cur.ramp_daily_recipients, cur.alert_email,
        cur.packs_enabled, cur.pack_recipients, cur.pack_recipients_price, cur.pack_storage_bytes, cur.pack_storage_price,
        cur.packs_role, cur.packs_note, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

REVOKE ALL ON FUNCTION fay_packs_apply(public.tenants, public.platform_settings) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_pack_month(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_add_packs(uuid, text, bigint) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_pack_recipients(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_budget(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_budget_set(uuid, smallint, text, text) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_pack_notices() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_pack_noticed(uuid, text, timestamptz) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_pack_rollover() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_platform_packs(date, uuid) FROM PUBLIC;
