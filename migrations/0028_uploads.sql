-- Phase 28: import mail from an uploaded mbox file or Google Takeout archive.
-- Uploads are imports of kind 'upload'. They never hold a password, so the
-- 0.1.22 worker, which claims only imports with one, leaves them alone.

ALTER TABLE imports ADD COLUMN kind text NOT NULL DEFAULT 'imap' CHECK (kind IN ('imap', 'upload'));

-- uploading: pieces arriving. reading: the worker lists what the file holds.
-- ready: waiting for the person to choose folders and start.
ALTER TABLE imports DROP CONSTRAINT imports_state_check;
ALTER TABLE imports ADD CONSTRAINT imports_state_check
    CHECK (state IN ('uploading', 'reading', 'ready', 'copying', 'syncing', 'finishing', 'paused', 'done',
        'failed', 'cancelled')) NOT VALID;
ALTER TABLE imports VALIDATE CONSTRAINT imports_state_check;
-- file: the upload could not be read, or unpacks to more than allowed.
ALTER TABLE imports DROP CONSTRAINT imports_reason_check;
ALTER TABLE imports ADD CONSTRAINT imports_reason_check
    CHECK (reason IN ('quota', 'provider_limit', 'login', 'imap_off', 'server', 'expired', 'mailbox', 'file')) NOT VALID;
ALTER TABLE imports VALIDATE CONSTRAINT imports_reason_check;
ALTER TABLE imports DROP CONSTRAINT imports_resume_check;
ALTER TABLE imports ADD CONSTRAINT imports_resume_check
    CHECK (resume IN ('reading', 'copying', 'syncing', 'finishing')) NOT VALID;
ALTER TABLE imports VALIDATE CONSTRAINT imports_resume_check;

-- One running import per mailbox, of either kind.
CREATE UNIQUE INDEX imports_running ON imports(tenant_id, mailbox_id)
    WHERE state IN ('uploading', 'reading', 'ready', 'copying', 'syncing', 'finishing', 'paused');
CREATE INDEX imports_uploads_due ON imports(next_run_at)
    WHERE kind = 'upload' AND state IN ('reading', 'copying', 'paused');

CREATE TABLE import_uploads (
    tenant_id uuid NOT NULL,
    import_id uuid NOT NULL,
    file_name text NOT NULL CHECK (length(file_name) BETWEEN 1 AND 255),
    size_bytes bigint NOT NULL CHECK (size_bytes > 0),
    -- The first piece's SHA-256, so choosing the same file again resumes.
    first_sha256 bytea NOT NULL CHECK (length(first_sha256) = 32),
    chunk_bytes integer NOT NULL CHECK (chunk_bytes > 0),
    chunks integer NOT NULL CHECK (chunks > 0),
    format text CHECK (format IN ('mbox', 'zip', 'tgz', 'gz')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_piece_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    uploaded_at timestamptz,
    -- The pieces are deleted after this, whatever the import's state.
    keep_until timestamptz NOT NULL,
    deleted_at timestamptz,
    -- What the reading pass found.
    messages bigint NOT NULL DEFAULT 0,
    unpacked_bytes bigint NOT NULL DEFAULT 0,
    skipped_entries integer NOT NULL DEFAULT 0,
    -- Where the copy carries on after a restart: the archive entry and the
    -- byte offset of the next message within it.
    resume_entry integer NOT NULL DEFAULT 0,
    resume_offset bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, import_id),
    FOREIGN KEY (tenant_id, import_id) REFERENCES imports ON DELETE CASCADE
);
CREATE INDEX import_uploads_kept ON import_uploads(keep_until) WHERE deleted_at IS NULL;
ALTER TABLE import_uploads ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON import_uploads USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

CREATE TABLE import_pieces (
    tenant_id uuid NOT NULL,
    import_id uuid NOT NULL,
    n integer NOT NULL CHECK (n >= 0),
    sha256 bytea NOT NULL CHECK (length(sha256) = 32),
    size_bytes integer NOT NULL CHECK (size_bytes > 0),
    PRIMARY KEY (tenant_id, import_id, n),
    FOREIGN KEY (tenant_id, import_id) REFERENCES import_uploads ON DELETE CASCADE
);
ALTER TABLE import_pieces ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON import_pieces USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- A failed message from an upload is kept as its own object for Download.
ALTER TABLE import_failures ADD COLUMN saved boolean NOT NULL DEFAULT false;

-- Room for one more upload under the operator's cap on all pending uploads,
-- across tenants. The lock makes two uploads starting at once take turns; the
-- caller inserts its upload in the same transaction.
CREATE FUNCTION fay_upload_room(p_size bigint, p_cap bigint) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('fay_upload_room'));
    -- A finished upload's file is already deleted; only its too-large messages stay.
    RETURN coalesce((SELECT sum(u.size_bytes) FROM public.import_uploads u JOIN public.imports i USING (tenant_id, import_id)
        WHERE u.deleted_at IS NULL AND i.state <> 'done'), 0) + p_size <= p_cap;
END $$;

-- Take one due upload for ten minutes.
CREATE FUNCTION fay_claim_upload() RETURNS TABLE(tenant uuid, import uuid, lease uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    RETURN QUERY UPDATE public.imports i SET lease_id=gen_random_uuid(),
        lease_expires_at=clock_timestamp()+interval '10 minutes'
        WHERE (i.tenant_id, i.import_id)=(
            SELECT q.tenant_id, q.import_id FROM public.imports q
            WHERE q.kind='upload' AND q.state IN ('reading', 'copying', 'paused')
            AND q.next_run_at<=clock_timestamp()
            AND (q.lease_expires_at IS NULL OR q.lease_expires_at<clock_timestamp())
            ORDER BY q.next_run_at LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING i.tenant_id, i.import_id, i.lease_id;
END $$;

-- Uploads whose pieces should go: cancelled, or the keep date passed. A
-- finished upload's pieces go at once; its too-large messages stay 7 days.
CREATE FUNCTION fay_uploads_to_delete() RETURNS TABLE(tenant uuid, import uuid, chunks integer)
LANGUAGE sql SECURITY DEFINER STABLE SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT u.tenant_id, u.import_id, u.chunks FROM public.import_uploads u JOIN public.imports i USING (tenant_id, import_id)
    WHERE u.deleted_at IS NULL AND (u.keep_until < clock_timestamp() OR i.state = 'cancelled')
    LIMIT 100
$$;

REVOKE ALL ON FUNCTION fay_upload_room(bigint, bigint) FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_claim_upload() FROM PUBLIC;
REVOKE ALL ON FUNCTION fay_uploads_to_delete() FROM PUBLIC;
