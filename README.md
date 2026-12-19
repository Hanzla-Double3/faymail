# FayMail

FayMail sends and receives mail through Maddy. Its HTTP API offers mailbox-scoped sending, sync, message details, raw MIME and attachment downloads. A built-in dashboard covers setup, keys, the inbox and sending. PostgreSQL stores tenant data, usage and message metadata. Raw mail uses local disk by default or a private S3-compatible bucket.

[Set up FayMail](SETUP.md) · [Receive and sync](SETUP.md#5-receive-and-sync) · [Send](SETUP.md#6-send) · [Notifications](SETUP.md#7-notifications) · [Dashboard](SETUP.md#8-dashboard) · [Architecture and roadmap](ARCHITECTURE.md) · [Phase history](PHASES.md) · [Agent guide](agent.md)

Each tenant sends through its own Resend or Amazon SES account, with idempotency, delivery status and signed provider callbacks. New mail can trigger a signed webhook or a browser push notification. All of this passes local tests, but live provider accounts and browser push services have not been tried. The inbound Maddy configuration runs offline. For the persistent inbox use `faymail receive`. The independent `serve` lab below records test captures only.

## Offline transport lab

Phase 1 is an offline mail transport prototype. It exercises stock Maddy 0.9.8, a Rust LMTP receiver, and two Rust SMTP sinks representing Resend and Amazon SES. See [the architecture plan](ARCHITECTURE.md) for the planned API, tenant accounts and release gates.

### Run the checks

Use Linux with local Docker Compose v2 or later, current stable Rust and Python 3.10+. Docker must be able to bind-mount local Unix sockets. The first run downloads crates and the Maddy image.

```sh
cargo test --locked
python3 tests/transport.py
```

The Python suite builds the Rust binary, runs an isolated temporary Compose project, sends synthetic mail, replaces the Maddy container, tests failures and waits for a live recipient update. It cleans up its container and temporary files on exit. Allow roughly 20 seconds after the build and image download.

### Inspect a local session

From the repository root, run these commands in one terminal.

```sh
cargo run --locked -- routes
cargo run --locked -- serve
```

In a second terminal, start Maddy and submit a message to the simulated inbound SMTP endpoint.

```sh
./lab up -d
python3 - <<'PY'
import sys
sys.path.insert(0, "tests")
from transport import send
send("inbound", "writer@outside.test", [("alice@one.test", 250)], "Hello")
send("submit", "bob@two.test", [("reader@outside.test", 250)], "Reply")
PY
./lab logs
find .local/capture -name '*.eml'
```

Stop Maddy with `./lab down` and stop the Rust process with Ctrl+C. Local queues and captures persist under the ignored `.local/` directory. Use synthetic messages only.

### How it works

- Edit [config/tenants.toml](config/tenants.toml) and rerun `cargo run --locked -- routes`. The generator validates the complete input before publishing address lists by atomic rename per file. Wait for Maddy to reload recipients, normally within 15 seconds. Stop Maddy before provider reassignments since the three files reload independently.
- [Maddy](config/maddy.conf) has networking disabled and uses only Unix sockets. The inbound endpoint accepts configured recipients, queues messages under `.local/queue` and delivers to `inbox.sock`. The separate submission endpoint selects a mock relay from the envelope sender. Only trusted local processes should have socket access.
- The Rust receiver captures raw messages by sink, envelope recipient and SHA-256 digest. An attempts file records repeat deliveries. Test-only marker files simulate failures after DATA. Captures are fixtures, not a production mailbox store.

### Findings and limits

The integration suite verifies rejection of unknown recipients, relay attempts and unauthorized envelope senders, queue recovery, dot transparency, selective retries and provider routing. In the mixed-recipient retry test, Maddy preserved identical bytes, including its Received header. Use a mailbox-scoped digest with a bounded retry window as a candidate for production deduplication. This test does not establish a globally unique delivery identifier.

The mock upstream's 451 and 550 responses reached the submitting client. On success Maddy returned a generic 250 response. Do not rely on receiving an upstream message ID through this path. Phase 4 correlates events using FayMail's own identifiers instead.

The offline transport lab runs independently of the database and HTTP API. It has no public SMTP, TLS or provider credentials. The lab trusts the local submitter to select the sender. The send API derives it from a scoped key and keeps each tenant's relay credentials separate. License selection is pending.
