FROM rust:1.100.1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY migrations migrations
COPY web web
# Cache mounts keep dependencies between builds without an extra stage.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/faymail /faymail

FROM debian:bookworm-slim
# dig checks domain ownership. CA certificates verify providers and webhooks.
RUN apt-get update \
    && apt-get install -y --no-install-recommends bind9-dnsutils ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /faymail /usr/local/bin/faymail
WORKDIR /app
USER 65534:65534
ENTRYPOINT ["faymail"]
CMD ["api"]
