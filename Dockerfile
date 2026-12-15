FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --release --locked --offline

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl zlib1g \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 /data
COPY --from=build /build/target/release/fluentd-s3 /usr/local/bin/
USER 10001:10001
EXPOSE 24224/tcp
ENTRYPOINT ["/usr/local/bin/fluentd-s3"]
