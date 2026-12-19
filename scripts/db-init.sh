#!/bin/sh
set -eu
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" --set=pass="$FAY_APP_PASSWORD" <<'SQL'
CREATE ROLE fay_app LOGIN PASSWORD :'pass';
SQL
