"""Generate secrets for a new local installation without overwriting existing settings."""
import os
import secrets

os.umask(0o077)
owner, app, master = (secrets.token_hex(32) for _ in range(3))
port = int(os.getenv("FAY_DB_PORT", "55439"))
with open(".env", "x") as out:
    out.write(f"""FAY_DB_PORT={port}
FAY_OWNER_PASSWORD={owner}
FAY_APP_PASSWORD={app}
MIGRATION_DATABASE_URL=postgres://fay_owner:{owner}@127.0.0.1:{port}/faymail
DATABASE_URL=postgres://fay_app:{app}@127.0.0.1:{port}/faymail
FAY_MASTER_KEY={master}
""")
