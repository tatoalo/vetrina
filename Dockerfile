FROM rust:1.100.1-slim-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-musl
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
 && echo 'fn main() {}' > src/main.rs \
 && touch src/lib.rs \
 && cargo build --release --locked --target x86_64-unknown-linux-musl \
 && rm -rf src
COPY src ./src
ARG VETRINA_VERSION=
RUN touch src/main.rs src/lib.rs \
 && cargo build --release --locked --target x86_64-unknown-linux-musl \
 && mkdir -p /out/state \
 && cp target/x86_64-unknown-linux-musl/release/vetrina /out/vetrina

FROM scratch
LABEL org.opencontainers.image.source="https://github.com/tatoalo/vetrina" \
      org.opencontainers.image.title="vetrina"
COPY --from=build /out/vetrina /vetrina
COPY --from=build --chown=1000:1000 /out/state /state
USER 1000:1000
ENV VETRINA_CONFIG=/config/vetrina.toml
EXPOSE 8080
HEALTHCHECK --interval=60s --timeout=10s --start-period=30s --retries=3 CMD ["/vetrina", "health"]
ENTRYPOINT ["/vetrina"]
CMD ["run"]
