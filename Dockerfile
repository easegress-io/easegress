FROM rust:1.95-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY ui ./ui
COPY examples ./examples
RUN cargo build --release --locked -p eg --features wasm -j 2

FROM debian:bookworm-slim
RUN groupadd --gid 65532 easegress \
    && useradd --uid 65532 --gid easegress --no-create-home easegress \
    && mkdir -p /var/lib/easegress \
    && chown easegress:easegress /var/lib/easegress
COPY --from=builder /src/target/release/eg /usr/local/bin/eg
USER 65532:65532
WORKDIR /var/lib/easegress
EXPOSE 19080 19081
ENTRYPOINT ["eg"]
CMD ["up", "--data-dir", "/var/lib/easegress"]
