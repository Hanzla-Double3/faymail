# Contributing

Open an issue before a large change so that the approach can be agreed first. Small fixes can go straight to a pull request.

1. Follow [SETUP.md](SETUP.md) to build and run FayMail.
2. Read the [working rules](agent.md#working-rules). They protect tenant isolation, mail durability and the promise never to send twice.
3. Add a test that fails without your change. The suites in `tests/` run against real Maddy and PostgreSQL containers.
4. Run the [checks](SETUP.md#10-repeatable-checks). CI runs the same ones.

Change `openapi.yaml` together with a route. A unit test compares the two. Add database changes as a new numbered migration.

Use synthetic addresses and messages only. Never commit `.env`, `.local/`, backups, keys or real mail. Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

Contributions are licensed under the [MIT License](LICENSE).
