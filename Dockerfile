# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release -p rustkins

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 rustkins \
    && mkdir -p /data \
    && chown rustkins:rustkins /data
COPY --from=build /src/target/release/rustkins /usr/local/bin/rustkins
USER rustkins
VOLUME ["/data"]
EXPOSE 18021
ENTRYPOINT ["rustkins"]
CMD ["serve", "--host", "0.0.0.0", "--port", "18021", "--data-dir", "/data"]
