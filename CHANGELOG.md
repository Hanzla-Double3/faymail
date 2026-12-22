# Changelog

Each release's notes are on its [GitHub release](https://github.com/Hanzla-Double3/faymail/releases). This file records what those pages cannot.

## 0.1.22

Importing mail from other providers over IMAP ([Phase 27](PHASES.md)), first published here. Fixes Finish pressed during a sync pass: the pass kept its lease, so the last pass waited up to 10 minutes. Now the lease is released and the last pass starts at once. Importing stays off until the operator sets `FAY_IMPORTS=on` and, in hosted mode, turns on **Importing mail** in the platform settings. Adds migration 0027.

## 0.1.21 — never published

CI on `main` caught the Finish bug above for the tagged commit, so the release workflow published nothing. The tag stays.

## 0.1.20 — never published

The `v0.1.20` tag was pushed by mistake on a commit whose `Cargo.toml` still said 0.1.19. The release workflow refused it at its version check, so no image or release exists. Tags are never moved, so the tag stays and 0.1.21 is the release that follows 0.1.19. Releases are now tagged with `scripts/release-tag`, which checks that the version bump is on `main` first.
