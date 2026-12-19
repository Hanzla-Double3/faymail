-- A dashboard session stands in for one key. It ends with the key.
CREATE TABLE sessions (
    tenant_id uuid NOT NULL,
    digest bytea NOT NULL CHECK (octet_length(digest)=32),
    key_id uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp()+interval '12 hours',
    PRIMARY KEY (tenant_id,digest),
    FOREIGN KEY (tenant_id,key_id) REFERENCES api_keys
);
ALTER TABLE sessions ENABLE ROW LEVEL SECURITY;
CREATE POLICY isolation ON sessions USING (tenant_id=nullif(current_setting('fay.tenant',true),'')::uuid);
