-- Phase 37: keys that may only answer mail. A scope of its own rather than a
-- flag, so that an earlier release refuses such a key instead of letting it
-- write to anyone.
ALTER TABLE api_keys DROP CONSTRAINT api_keys_scope_check;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_scope_check
    CHECK (scope IN ('admin','mail:read','mail:send','mail:read_send','mail:reply','mail:imap'));

-- The received message that a send from such a key answers, for its limits and
-- the Auto-Submitted header.
ALTER TABLE sends ADD COLUMN answers bigint;
CREATE INDEX sends_answers ON sends(tenant_id, mailbox_id, created_at) WHERE answers IS NOT NULL;
