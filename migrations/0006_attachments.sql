ALTER TABLE sends
    -- The last `cc` recipients are Cc. The others are To.
    ADD COLUMN cc integer NOT NULL DEFAULT 0,
    -- Bytes in the order described by content->'attachments'. Kept apart from
    -- content so that status queries never read them.
    ADD COLUMN attachments bytea[],
    ADD COLUMN attachment_bytes bigint NOT NULL DEFAULT 0,
    ADD CHECK (cc >= 0 AND cc < cardinality(recipients)),
    ADD CHECK ((attachments IS NULL) = (attachment_bytes = 0)),
    ADD CHECK (attachments IS NULL OR content IS NOT NULL);
-- Most files are compressed already.
ALTER TABLE sends ALTER COLUMN attachments SET STORAGE EXTERNAL;
CREATE INDEX sends_attachments ON sends(tenant_id) INCLUDE (attachment_bytes) WHERE attachment_bytes > 0;

-- Several statements drop the content once an outcome is final. The files
-- always go with it.
CREATE FUNCTION fay_drop_attachments() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    NEW.attachments := NULL;
    NEW.attachment_bytes := 0;
    RETURN NEW;
END $$;
CREATE TRIGGER drop_attachments BEFORE UPDATE ON sends FOR EACH ROW
    WHEN (NEW.content IS NULL AND OLD.attachments IS NOT NULL) EXECUTE FUNCTION fay_drop_attachments();
