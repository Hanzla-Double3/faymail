-- Phase 36: one key that reads and sends as one mailbox, for assistants that
-- answer mail. It is still bound to its mailbox like every other mailbox key.
-- Earlier releases do not know the scope and refuse such a key everywhere.
ALTER TABLE api_keys DROP CONSTRAINT api_keys_scope_check;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_scope_check
    CHECK (scope IN ('admin','mail:read','mail:send','mail:read_send','mail:imap'));
