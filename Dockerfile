# syntax=docker/dockerfile:1

FROM node:22-bookworm-slim AS node

FROM golang:1.25.1-bookworm AS go

FROM rust:1-slim-bookworm AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release -p rustkins

FROM scratch AS binary
COPY --from=build /src/target/release/rustkins /rustkins

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ansible \
        ca-certificates \
        curl \
        etcd-client \
        fonts-liberation \
        gcc \
        git \
        jq \
        libasound2 \
        libatk-bridge2.0-0 \
        libatk1.0-0 \
        libatspi2.0-0 \
        libc6-dev \
        libcairo2 \
        libcups2 \
        libdbus-1-3 \
        libdrm2 \
        libgbm1 \
        libglib2.0-0 \
        libgtk-3-0 \
        libnspr4 \
        libnss3 \
        libpango-1.0-0 \
        libstdc++6 \
        libx11-6 \
        libxcb1 \
        libxcomposite1 \
        libxdamage1 \
        libxext6 \
        libxfixes3 \
        libxkbcommon0 \
        libxrandr2 \
        make \
        openssh-client \
        openssl \
        php-bcmath \
        php-cli \
        php-curl \
        php-intl \
        php-mbstring \
        php-mysql \
        php-xml \
        php-zip \
        postgresql-client \
        python3 \
        python-is-python3 \
        rsync \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 rustkins \
    && groupadd --gid 1000 runner \
    && groupadd --gid 968 docker \
    && useradd --uid 1000 --gid 1000 --no-create-home --home-dir /data/home --shell /bin/bash runner \
    && usermod -aG docker rustkins \
    && usermod -aG docker runner \
    && mkdir -p /data /data/home /etc/etcd /var/www/vhosts/dellsdancecenter.com /usr/local/lib/docker/cli-plugins \
    && chown rustkins:rustkins /data /data/home \
    && chown 1000:1000 /var/www/vhosts/dellsdancecenter.com

ARG DOCKER_VERSION=29.10.2
ARG COMPOSE_VERSION=v5.8.1
ARG BUILDX_VERSION=v0.39.1
RUN curl -fsSL "https://download.docker.com/linux/static/stable/x86_64/docker-${DOCKER_VERSION}.tgz" \
        | tar -xz --strip-components=1 -C /usr/local/bin docker/docker \
    && curl -fsSL "https://github.com/docker/compose/releases/download/${COMPOSE_VERSION}/docker-compose-linux-x86_64" \
        -o /usr/local/lib/docker/cli-plugins/docker-compose \
    && curl -fsSL "https://github.com/docker/buildx/releases/download/${BUILDX_VERSION}/buildx-${BUILDX_VERSION}.linux-amd64" \
        -o /usr/local/lib/docker/cli-plugins/docker-buildx \
    && chmod +x /usr/local/bin/docker /usr/local/lib/docker/cli-plugins/docker-compose /usr/local/lib/docker/cli-plugins/docker-buildx \
    && ln -sf bash /bin/sh
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -sf ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -sf ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
COPY --from=go /usr/local/go /usr/local/go
ENV PATH="/usr/local/go/bin:${PATH}"
ENV HOME=/data/home
COPY --from=build /src/target/release/rustkins /usr/local/bin/rustkins
USER rustkins
VOLUME ["/data"]
EXPOSE 18021
ENTRYPOINT ["rustkins"]
CMD ["serve", "--host", "0.0.0.0", "--port", "18021", "--data-dir", "/data"]
