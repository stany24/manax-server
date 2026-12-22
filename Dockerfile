# syntax=docker/dockerfile:1

# The library is a sibling repository: it comes from the `library` build context (see compose.yaml).
FROM rust:1.100-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends libsqlite3-dev
WORKDIR /src
COPY --from=library Cargo.toml /src/manax-library/
COPY --from=library src /src/manax-library/src
COPY --from=library sources /src/manax-library/sources
COPY Cargo.toml Cargo.lock build.rs /src/manax-server/
COPY src /src/manax-server/src
COPY migrations /src/manax-server/migrations
COPY templates /src/manax-server/templates
COPY locales /src/manax-server/locales
# Benchmarks stay out of the image, but Cargo refuses a manifest whose targets are missing: empty stand-ins.
RUN mkdir manax-library/benches manax-server/benches \
    && touch manax-library/benches/library.rs manax-server/benches/api.rs manax-server/benches/media.rs
RUN cargo build --release --locked --manifest-path manax-server/Cargo.toml

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends libsqlite3-0 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/manax-server/target/release/manax-server /usr/local/bin/
COPY LICENSE-MIT LICENSE-APACHE THIRD-PARTY-LICENSES /usr/share/doc/manax-server/
# Database, settings and logs live in the volume so they survive a new image.
# The server runs unprivileged: save points must be writable by this uid.
ENV MANAX_DATA_DIR=/data
RUN mkdir /data && chown 1654:1654 /data
USER 1654:1654
EXPOSE 5246
VOLUME /data
ENTRYPOINT ["manax-server"]
