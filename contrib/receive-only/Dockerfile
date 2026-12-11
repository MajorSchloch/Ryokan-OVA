FROM rust:1-trixie@sha256:5d05167b28cef0fa3a6c781cd77949386848191f3382e82cf53bd1277a47a98f AS build
WORKDIR /worker
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked --bin ryokan-receive-only

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
COPY --from=build /worker/target/release/ryokan-receive-only /usr/local/bin/ryokan-receive-only
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/ryokan-receive-only"]
CMD ["--watch", "/spool"]
