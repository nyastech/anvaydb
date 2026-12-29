# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
FROM rust:1.100.0-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67 AS build
RUN apt-get update && apt-get install -y --no-install-recommends clang g++ libclang-dev make
WORKDIR /source
COPY . .
# The compiled dependencies stay in the build cache, not in the image. Cargo goes
# by file times, so new ones keep it from reusing a server built from other files.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build \
    find . -type f -exec touch {} + \
    && cargo build --release --locked -p anvay-api --target-dir /build \
    && cp /build/release/anvaydb /anvaydb && mkdir /data

# No shell and no package manager. Runs as user 65532.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=build /anvaydb /usr/local/bin/anvaydb
COPY LICENSE /usr/share/doc/anvaydb/LICENSE
# A new volume takes over this folder's owner.
COPY --from=build --chown=65532:65532 --chmod=700 /data /data
ARG VERSION=unreleased
ARG REVISION=unknown
LABEL org.opencontainers.image.source=https://github.com/nyastech/anvaydb \
      org.opencontainers.image.licenses=Apache-2.0 \
      org.opencontainers.image.version=$VERSION \
      org.opencontainers.image.revision=$REVISION
# Reachable from outside the container only as far as its ports are published.
ENV ANVAY_LISTEN=0.0.0.0:3141
VOLUME /data
EXPOSE 3141
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s --start-interval=1s CMD ["anvaydb", "health"]
ENTRYPOINT ["anvaydb"]
CMD ["serve", "--data-dir", "/data"]
