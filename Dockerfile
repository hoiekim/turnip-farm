# Builds the farm's image: the server (src/server) and the client, served
# from build/. CI builds it (see the `image` job in
# .github/workflows/ci.yml) and CD publishes it as turnip-farm (see
# .github/workflows/cd.yml), the image production runs (docs/DEPLOYMENT.md).
# The maintainer scripts are not in it: they run with Bun from a checkout
# (docs/DEPLOYMENT.md §5).
FROM oven/bun:1.4.4 AS client-builder

WORKDIR /app

COPY package.json bun.lock ./
COPY tsconfig.json vite.config.ts ./
COPY src src
COPY db db

# The farm has no eslint/lint script, so there is no lint step here; the
# checks this builder runs are typecheck and the unit tests.
RUN bun install --frozen-lockfile
RUN bun run typecheck
RUN bun test
RUN bun run build-client

# dbmate's npm package ships one native binary per platform.
RUN cp node_modules/@dbmate/linux-*/bin/dbmate /usr/local/bin/dbmate

FROM rust:1.97.0-slim-trixie AS server-builder

WORKDIR /app

# cmake + C and C++ compilers + make: the native dependencies build C
# and C++ code. `flate2` with the `zlib-ng` backend pulls in
# `libz-ng-sys`, whose build script drives cmake
# (`cmake::Config::new("src/zlib-ng")`); cmake needs a C++ compiler for
# its compiler detection (`c++`) and a build program (`make` for the
# "Unix Makefiles" generator), and the other native crates (aws-lc-sys,
# ring, libmimalloc-sys) likewise build C via cmake or cc. The base
# image ships gcc/libc6-dev, but the stage installs them explicitly so
# the build does not depend on the base image's contents.
RUN apt-get update \
  && apt-get install -y --no-install-recommends cmake gcc g++ libc6-dev make \
  && rm -rf /var/lib/apt/lists/*

# rust-toolchain.toml names the image's Rust version, and adds Clippy to it.
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY src/server src/server

# Build the release binaries. Clippy and the unit tests run in CI's
# `conformance` job (which has a database); they do not run here, so
# the image build stays a build and does not need a database.
RUN cargo build --locked --release --bin turnip-farm-server --bin turnip-farm-healthcheck

# The Debian release the server is built on (trixie), so its glibc matches.
FROM debian:trixie-slim

# The root certificates Apple, R2 and the auth service are checked against.
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates \
  && rm -rf /var/lib/apt/lists/*

# An unprivileged user, uid 1000.
RUN useradd --uid 1000 --user-group --no-create-home --shell /usr/sbin/nologin turnip

WORKDIR /app

# The server serves the client from ../client beside its own directory.
COPY --from=client-builder /usr/local/bin/dbmate /usr/local/bin/dbmate
COPY --from=client-builder /app/build/client ./build/client
COPY --from=client-builder /app/db/migrations ./db/migrations
COPY --from=server-builder /app/target/release/turnip-farm-server /app/target/release/turnip-farm-healthcheck ./build/server/

USER turnip

ENV PORT=3000
ENV CLIENT_DIR=/app/build/client
EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
  CMD ["/app/build/server/turnip-farm-healthcheck"]

# Migrations are additive and re-runnable (BACKEND_DESIGN.md §2), so applying
# them on every start is safe. --wait rides out a database that is still
# starting.
CMD ["sh", "-c", "dbmate --wait --no-dump-schema migrate && exec /app/build/server/turnip-farm-server"]
