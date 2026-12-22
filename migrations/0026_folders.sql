-- Folders. The INBOX stays what it was: mail with no folder, using the
-- mailbox's UIDVALIDITY. Other folders have their own UIDVALIDITY. UIDs in
-- every folder come from the mailbox's one counter (`last_email_id`), so they
-- rise and are never reused; each folder records the highest UID it was
-- given, for UIDNEXT.

CREATE TABLE folders (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL,
    folder_id uuid NOT NULL DEFAULT gen_random_uuid(),
    -- The name as IMAP sends it (modified UTF-7), with "/" between levels.
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200 AND name !~ '[\x00-\x1f\x7f*%]'
        AND name NOT LIKE '/%' AND name NOT LIKE '%/' AND name NOT LIKE '%//%'
        AND upper(name) <> 'INBOX' AND upper(name) NOT LIKE 'INBOX/%'),
    -- RFC 6154 special use. Special folders cannot be renamed or deleted.
    special text CHECK (special IN ('sent', 'drafts', 'trash', 'junk', 'archive')),
    uid_validity integer NOT NULL
        DEFAULT greatest(1, (extract(epoch FROM clock_timestamp())::bigint % 2147483647)::integer),
    last_uid bigint NOT NULL DEFAULT 0,
    subscribed boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, mailbox_id, folder_id),
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes ON DELETE CASCADE
);
CREATE UNIQUE INDEX folders_name ON folders(tenant_id, mailbox_id, lower(name));
CREATE UNIQUE INDEX folders_special ON folders(tenant_id, mailbox_id, special) WHERE special IS NOT NULL;
ALTER TABLE folders ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON folders USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);

-- NULL folder: the INBOX. No foreign key, so removed messages, which keep
-- their rows, do not stop a folder from being deleted.
ALTER TABLE mail
    ADD COLUMN folder_id uuid,
    -- The date a mail app gave with APPEND, or the original date of imported
    -- mail. IMAP shows it as INTERNALDATE; received_at stays the arrival time.
    ADD COLUMN internal_date timestamptz;
CREATE INDEX mail_folder ON mail(tenant_id, mailbox_id, folder_id, email_id) WHERE state = 'ready';

ALTER TABLE mailboxes
    -- The highest UID given to the INBOX, for its UIDNEXT.
    ADD COLUMN inbox_uid bigint NOT NULL DEFAULT 0,
    -- Keep a copy of mail sent through the API in Sent.
    ADD COLUMN keep_sent boolean NOT NULL DEFAULT false;
UPDATE mailboxes SET inbox_uid = last_email_id;
-- Mailboxes already used from mail apps start keeping sent mail. Others,
-- often used only for API mail, opt in so their storage does not change.
UPDATE mailboxes SET keep_sent = true WHERE imap AND receives;

-- The standard folders of a mailbox that receives mail.
CREATE FUNCTION fay_default_folders(t uuid, m uuid) RETURNS void
LANGUAGE sql AS $$
    INSERT INTO folders(tenant_id, mailbox_id, name, special)
    SELECT t, m, f.name, f.special
    FROM (VALUES ('Sent', 'sent'), ('Drafts', 'drafts'), ('Archive', 'archive'), ('Junk', 'junk'), ('Trash', 'trash')) f(name, special)
    WHERE NOT EXISTS (SELECT 1 FROM folders x WHERE x.tenant_id = t AND x.mailbox_id = m
        AND (x.special = f.special OR lower(x.name) = lower(f.name)))
$$;
CREATE FUNCTION fay_mailbox_folders() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM fay_default_folders(NEW.tenant_id, NEW.mailbox_id);
    RETURN NULL;
END $$;
CREATE TRIGGER mailbox_folders AFTER INSERT ON mailboxes
    FOR EACH ROW WHEN (NEW.receives) EXECUTE FUNCTION fay_mailbox_folders();
SELECT fay_default_folders(tenant_id, mailbox_id) FROM mailboxes WHERE receives;

-- As in 0025, for any folder. Mail in the INBOX counts toward its UIDNEXT,
-- creates a notification event and may take a storage pack. Mail filed in
-- another folder (a copy, an upload or a sent copy) does neither, and is
-- refused once its folder is gone.
CREATE OR REPLACE FUNCTION fay_promote(t uuid, m uuid, obj uuid) RETURNS boolean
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
        AND object_id=obj AND state IN ('uploading','held') FOR UPDATE;
    IF folder IS NOT NULL AND NOT EXISTS (SELECT 1 FROM folders f WHERE f.tenant_id=t AND f.mailbox_id=m
            AND f.folder_id=folder) THEN
        RETURN false;
    END IF;
    -- A pack only for mail the mailbox itself has room for.
    IF folder IS NULL AND available < bytes AND EXISTS (SELECT 1 FROM mailboxes WHERE tenant_id=t AND mailbox_id=m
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
    IF folder IS NULL THEN
        INSERT INTO mail_events(tenant_id,mailbox_id,email_id) VALUES(t,m,cursor_id);
    ELSE
        UPDATE folders SET last_uid=cursor_id WHERE tenant_id=t AND mailbox_id=m AND folder_id=folder;
    END IF;
    RETURN true;
END $$;

REVOKE ALL ON FUNCTION fay_default_folders(uuid, uuid) FROM PUBLIC;

-- When the send worker stored the copy of an API send in the Sent folder.
-- Set before storing, so a copy is made at most once.
ALTER TABLE sends ADD COLUMN filed_at timestamptz;
