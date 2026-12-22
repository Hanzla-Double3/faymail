-- Phase 27: copy mail from another provider over IMAP, then keep it in step
-- until the move is finished.

-- Off until the operator turns it on. Self-hosted servers also need FAY_IMPORTS=on.
ALTER TABLE platform_settings ADD COLUMN imports_enabled boolean NOT NULL DEFAULT false;

-- Normalised Message-ID (lowercase, no angle brackets), so a message is copied
-- once however many folders or labels hold it.
ALTER TABLE mail ADD COLUMN message_id text CHECK (length(message_id) <= 998);
CREATE INDEX mail_message_id ON mail(tenant_id, mailbox_id, message_id) WHERE message_id IS NOT NULL;
CREATE INDEX mail_checksum ON mail(tenant_id, mailbox_id, checksum) WHERE message_id IS NULL;

CREATE TABLE imports (
    tenant_id uuid NOT NULL,
    import_id uuid NOT NULL DEFAULT gen_random_uuid(),
    mailbox_id uuid NOT NULL,
    -- copying: the first pass. syncing: first pass done, new mail is fetched
    -- every 10 minutes. finishing: one last pass, then the password goes.
    state text NOT NULL DEFAULT 'copying'
        CHECK (state IN ('copying', 'syncing', 'finishing', 'paused', 'done', 'failed', 'cancelled')),
    -- Why the import is paused or failed, or how it ended.
    reason text CHECK (reason IN ('quota', 'provider_limit', 'login', 'imap_off', 'server', 'expired', 'mailbox')),
    -- The state to return to when a pause ends.
    resume text CHECK (resume IN ('copying', 'syncing', 'finishing')),
    -- What went wrong last, in plain words, and the old server's own reply,
    -- shortened. Neither contains the password.
    error text CHECK (length(error) <= 500),
    detail text CHECK (length(detail) <= 500),
    preset text NOT NULL CHECK (length(preset) <= 40),
    host text NOT NULL CHECK (length(host) <= 253),
    port integer NOT NULL CHECK (port BETWEEN 1 AND 65535),
    username text NOT NULL CHECK (length(username) BETWEEN 1 AND 320),
    -- Sealed with the master key. The API role cannot select this column.
    secret bytea,
    use_packs boolean NOT NULL DEFAULT false,
    created_by text NOT NULL DEFAULT '' CHECK (length(created_by) <= 200),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    first_pass_at timestamptz,
    last_pass_at timestamptz,
    finished_at timestamptz,
    secret_deleted_at timestamptz,
    next_run_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    -- Back-off steps after the old server refused a connection.
    backoff smallint NOT NULL DEFAULT 0,
    login_failures smallint NOT NULL DEFAULT 0,
    -- The last pause or failure the owner was emailed about, cleared when it ends.
    noticed text,
    copied_noticed boolean NOT NULL DEFAULT false,
    lease_id uuid,
    lease_expires_at timestamptz,
    PRIMARY KEY (tenant_id, import_id),
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes ON DELETE CASCADE
);
CREATE UNIQUE INDEX imports_active ON imports(tenant_id, mailbox_id)
    WHERE state IN ('copying', 'syncing', 'finishing', 'paused');
CREATE INDEX imports_due ON imports(next_run_at) WHERE state IN ('copying', 'syncing', 'finishing', 'paused');
ALTER TABLE imports ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON imports USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

CREATE TABLE import_folders (
    tenant_id uuid NOT NULL,
    import_id uuid NOT NULL,
    -- The folder name as the old server sends it.
    source text NOT NULL CHECK (length(source) BETWEEN 1 AND 1000),
    -- The FayMail folder: NULL target means INBOX.
    target text CHECK (length(target) BETWEEN 1 AND 200),
    special text CHECK (special IN ('sent', 'drafts', 'trash', 'junk', 'archive', 'all')),
    selected boolean NOT NULL,
    position integer NOT NULL,
    uid_validity bigint,
    last_uid bigint NOT NULL DEFAULT 0,
    messages integer NOT NULL DEFAULT 0,
    bytes bigint NOT NULL DEFAULT 0,
    imported integer NOT NULL DEFAULT 0,
    present integer NOT NULL DEFAULT 0,
    failed integer NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, import_id, source),
    FOREIGN KEY (tenant_id, import_id) REFERENCES imports ON DELETE CASCADE
);
ALTER TABLE import_folders ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON import_folders USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- Messages the old server would not hand over, or that are too large.
CREATE TABLE import_failures (
    tenant_id uuid NOT NULL,
    import_id uuid NOT NULL,
    failure_id uuid NOT NULL DEFAULT gen_random_uuid(),
    source text NOT NULL,
    uid_validity bigint NOT NULL,
    uid bigint NOT NULL,
    internal_date timestamptz,
    subject text CHECK (length(subject) <= 300),
    size_bytes bigint,
    kind text NOT NULL CHECK (kind IN ('unreadable', 'too_large')),
    -- In plain words, then the old server's own reply when there is one.
    error text CHECK (length(error) <= 500),
    detail text CHECK (length(detail) <= 500),
    retry boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, import_id, failure_id),
    UNIQUE (tenant_id, import_id, source, uid_validity, uid),
    FOREIGN KEY (tenant_id, import_id) REFERENCES imports ON DELETE CASCADE
);
ALTER TABLE import_failures ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON import_failures USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- Take one due import for ten minutes. At most two connections to one old
-- server at a time, so it does not lock the account for too many logins.
CREATE FUNCTION fay_claim_import() RETURNS TABLE(tenant uuid, import uuid, lease uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    RETURN QUERY UPDATE public.imports i SET lease_id=gen_random_uuid(),
        lease_expires_at=clock_timestamp()+interval '10 minutes'
        WHERE (i.tenant_id, i.import_id)=(
            SELECT q.tenant_id, q.import_id FROM public.imports q
            WHERE q.state IN ('copying', 'syncing', 'finishing', 'paused')
            AND q.next_run_at<=clock_timestamp()
            AND (q.lease_expires_at IS NULL OR q.lease_expires_at<clock_timestamp())
            AND q.secret IS NOT NULL
            AND NOT (q.state='paused' AND q.reason IN ('login', 'imap_off'))
            AND (SELECT count(*) FROM public.imports b WHERE lower(b.host)=lower(q.host)
                AND b.lease_expires_at>clock_timestamp())<2
            ORDER BY q.next_run_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING i.tenant_id, i.import_id, i.lease_id;
END $$;

-- The sealed password of one of the current tenant's running imports. The
-- column itself is not readable, so listing imports never exposes it.
CREATE FUNCTION fay_import_secret(p_import uuid) RETURNS bytea
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT secret FROM public.imports
    WHERE tenant_id=nullif(current_setting('fay.tenant', true), '')::uuid AND import_id=p_import
        AND state IN ('copying', 'syncing', 'finishing', 'paused')
$$;

-- The same as fay_promote, for imported mail: no webhook or push events, and
-- storage packs only when this import was allowed to add them.
CREATE FUNCTION fay_promote_import(t uuid, m uuid, obj uuid, packs boolean) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    available bigint;
    bytes bigint;
    cursor_id bigint;
    folder uuid;
BEGIN
    PERFORM 1 FROM tenants WHERE tenant_id=t FOR UPDATE;
    PERFORM public.fay_pack_month(t);
    SELECT quota_bytes+pack_bytes-used_bytes INTO STRICT available FROM tenants WHERE tenant_id=t;
    SELECT size_bytes, folder_id INTO STRICT bytes, folder FROM mail WHERE tenant_id=t AND mailbox_id=m
        AND object_id=obj AND state='uploading' FOR UPDATE;
    IF folder IS NOT NULL AND NOT EXISTS (SELECT 1 FROM folders f WHERE f.tenant_id=t AND f.mailbox_id=m
            AND f.folder_id=folder) THEN
        RETURN false;
    END IF;
    IF packs AND available < bytes AND EXISTS (SELECT 1 FROM mailboxes WHERE tenant_id=t AND mailbox_id=m
            AND active AND (quota_bytes IS NULL OR quota_bytes-used_bytes>=bytes)) THEN
        available := available + public.fay_add_packs(t, 'storage', bytes - available);
    END IF;
    IF available < bytes THEN RETURN false; END IF;
    UPDATE mailboxes SET last_email_id=last_email_id+1, used_bytes=used_bytes+bytes,
            inbox_uid=CASE WHEN folder IS NULL THEN last_email_id+1 ELSE inbox_uid END
        WHERE tenant_id=t AND mailbox_id=m AND active
        AND (quota_bytes IS NULL OR quota_bytes-used_bytes>=bytes)
        RETURNING last_email_id INTO cursor_id;
    IF NOT FOUND THEN RETURN false; END IF;
    UPDATE tenants SET used_bytes=used_bytes+bytes WHERE tenant_id=t;
    UPDATE mail SET email_id=cursor_id,state='ready' WHERE tenant_id=t AND mailbox_id=m AND object_id=obj;
    IF folder IS NOT NULL THEN
        UPDATE folders SET last_uid=cursor_id WHERE tenant_id=t AND mailbox_id=m AND folder_id=folder;
    END IF;
    RETURN true;
END $$;

-- Imports the API emails the owner about: 'copied' once when the first copy
-- finishes, then pauses, a failure, or the password deleted after 14 days.
CREATE FUNCTION fay_import_event(p_state text, p_reason text) RETURNS text
LANGUAGE sql IMMUTABLE SET search_path = pg_catalog AS $$
    SELECT CASE
        WHEN p_state='paused' AND p_reason IN ('quota', 'login', 'imap_off') THEN 'paused:' || p_reason
        WHEN p_state='failed' THEN 'failed'
        WHEN p_state='done' AND p_reason='expired' THEN 'expired'
        ELSE '' END
$$;

CREATE FUNCTION fay_import_notices() RETURNS TABLE(tenant uuid, import uuid, mailbox text, owner text,
    event text)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT i.tenant_id, i.import_id, m.address, t.owner_email,
        CASE WHEN public.fay_import_event(i.state, i.reason) <> '' THEN public.fay_import_event(i.state, i.reason)
            ELSE 'copied' END
    FROM public.imports i JOIN public.mailboxes m USING (tenant_id, mailbox_id)
    JOIN public.tenants t USING (tenant_id)
    WHERE t.owner_email IS NOT NULL AND (
        (public.fay_import_event(i.state, i.reason) <> ''
            AND public.fay_import_event(i.state, i.reason) IS DISTINCT FROM i.noticed)
        OR (public.fay_import_event(i.state, i.reason) = '' AND i.first_pass_at IS NOT NULL
            AND NOT i.copied_noticed AND i.state IN ('syncing', 'finishing', 'done')))
$$;

CREATE FUNCTION fay_import_noticed(p_tenant uuid, p_import uuid, p_event text) RETURNS void
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    UPDATE public.imports SET noticed=CASE WHEN p_event='copied' THEN noticed ELSE p_event END,
        copied_noticed=copied_noticed OR p_event='copied'
    WHERE tenant_id=p_tenant AND import_id=p_import
$$;

-- Whether this server allows imports at all (the operator switch).
CREATE FUNCTION fay_imports_enabled() RETURNS boolean
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT imports_enabled FROM public.platform_settings
$$;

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
        packs_role, packs_note, imports_enabled,
        updated_at) = (cur.signups_open, cur.trial_days,
        cur.trial_quota_bytes, cur.trial_daily_recipients, cur.trial_mailboxes,
        cur.trial_domains, cur.free_enabled, cur.free_quota_bytes,
        cur.free_daily_recipients, cur.free_mailboxes, cur.free_domains, cur.plans, cur.plans_note,
        cur.legal_links, cur.trial_monthly_recipients, cur.free_monthly_recipients,
        cur.send_only_addresses, cur.pause_grace_days, cur.upgrade_url, cur.delete_paused_days,
        cur.hold_bounce_percent, cur.hold_complaint_percent, cur.hold_min_recipients, cur.hold_min_complaints,
        cur.ramp_days, cur.ramp_daily_recipients, cur.alert_email,
        cur.packs_enabled, cur.pack_recipients, cur.pack_recipients_price, cur.pack_storage_bytes, cur.pack_storage_price,
        cur.packs_role, cur.packs_note, cur.imports_enabled, cur.updated_at);
    RETURN public.fay_platform_settings();
END $$;

REVOKE ALL ON FUNCTION fay_claim_import() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_import_secret(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_promote_import(uuid, uuid, uuid, boolean) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_import_notices() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_import_noticed(uuid, uuid, text) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_imports_enabled() FROM PUBLIC;
