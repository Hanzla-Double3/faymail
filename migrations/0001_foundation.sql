CREATE TABLE tenants (
    tenant_id uuid PRIMARY KEY,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
    quota_bytes bigint NOT NULL CHECK (quota_bytes > 0),
    used_bytes bigint NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE domains (
    tenant_id uuid NOT NULL REFERENCES tenants,
    domain text NOT NULL,
    challenge text NOT NULL,
    verified_at timestamptz,
    PRIMARY KEY (tenant_id, domain)
);
-- A pending challenge must never reserve another customer's domain.
CREATE UNIQUE INDEX verified_owner ON domains(domain) WHERE verified_at IS NOT NULL;

CREATE TABLE mailboxes (
    tenant_id uuid NOT NULL,
    mailbox_id uuid NOT NULL DEFAULT gen_random_uuid(),
    domain text NOT NULL,
    address text UNIQUE NOT NULL CHECK (split_part(address,'@',2) = domain),
    quota_bytes bigint CHECK (quota_bytes > 0),
    used_bytes bigint NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    active boolean NOT NULL DEFAULT true,
    PRIMARY KEY (tenant_id, mailbox_id),
    FOREIGN KEY (tenant_id, domain) REFERENCES domains
);

CREATE TABLE relay_settings (
    tenant_id uuid PRIMARY KEY REFERENCES tenants,
    provider text NOT NULL CHECK (provider IN ('resend','ses')),
    region text,
    encrypted_credentials bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((provider = 'ses') = (region IS NOT NULL))
);

CREATE TABLE api_keys (
    tenant_id uuid NOT NULL REFERENCES tenants,
    key_id uuid NOT NULL DEFAULT gen_random_uuid(),
    mailbox_id uuid,
    scope text NOT NULL CHECK (scope IN ('admin','mail:read','mail:send')),
    push_register boolean NOT NULL DEFAULT false,
    prefix text NOT NULL,
    digest bytea NOT NULL UNIQUE CHECK (octet_length(digest) = 32),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz,
    revoked_at timestamptz,
    last_used_at timestamptz,
    PRIMARY KEY (tenant_id, key_id),
    FOREIGN KEY (tenant_id, mailbox_id) REFERENCES mailboxes,
    CHECK ((scope = 'admin') = (mailbox_id IS NULL)),
    CHECK (NOT push_register OR scope = 'mail:read')
);

CREATE TABLE audit_events (
    tenant_id uuid NOT NULL REFERENCES tenants,
    actor uuid,
    action text NOT NULL,
    subject text NOT NULL,
    occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY (tenant_id, actor) REFERENCES api_keys
);

DO $$
DECLARE tbl text;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['tenants','domains','mailboxes','relay_settings','api_keys','audit_events']
    LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',tbl);
        EXECUTE format('CREATE POLICY isolation ON %I USING
          (tenant_id = nullif(current_setting(''fay.tenant'', true), '''')::uuid)',tbl);
    END LOOP;
END $$;
