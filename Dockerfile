FROM rust:1.100.1-slim-bookworm AS build
WORKDIR /src
# Dependencies get their own layer, built against an empty program, so a change
# to FayMail alone reuses them from the layer cache.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' >src/main.rs \
    && cargo build --release --locked && rm -rf src
COPY src src
COPY migrations migrations
COPY web web
COPY openapi.yaml ./
# Cargo compares file dates. Touching the entry point always rebuilds FayMail
# itself, so an older version built after a newer one never reuses its binary.
RUN touch src/main.rs && cargo build --release --locked && cp target/release/faymail /faymail

FROM debian:bookworm-slim
# dig checks domain ownership. CA certificates verify providers and webhooks.
RUN apt-get update \
    && apt-get install -y --no-install-recommends bind9-dnsutils ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /faymail /usr/local/bin/faymail
# A second copy that may bind port 993 for IMAP. Only the imap service runs it,
# because a file capability makes exec fail where every capability is dropped.
RUN apt-get update \
    && apt-get install -y --no-install-recommends libcap2-bin \
    && cp /usr/local/bin/faymail /usr/local/bin/faymail-imap \
    && setcap cap_net_bind_service=+ep /usr/local/bin/faymail-imap \
    && apt-get purge -y libcap2-bin && apt-get autoremove -y \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
USER 65534:65534
ENTRYPOINT ["faymail"]
CMD ["api"]
