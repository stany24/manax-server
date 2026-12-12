# syntax=docker/dockerfile:1

# The library is a sibling repository: it comes from the `library` build context (see compose.yaml).
FROM rust:1.100-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends libsqlite3-dev
WORKDIR /src
COPY --from=library Cargo.toml /src/manax-library/
COPY --from=library src /src/manax-library/src
COPY Cargo.toml Cargo.lock /src/manax-server/
COPY src /src/manax-server/src
COPY migrations /src/manax-server/migrations
RUN cargo build --release --locked --manifest-path manax-server/Cargo.toml

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends libsqlite3-0 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/manax-server/target/release/manax-server /usr/local/bin/
# Database, settings and logs live in the volume so they survive a new image.
# The uid is the one of the C# image (`$APP_UID`), so that a volume or save point it wrote stays writable.
ENV MANAX_DATA_DIR=/data
RUN mkdir /data && chown 1654:1654 /data
USER 1654:1654
EXPOSE 5246
VOLUME /data
ENTRYPOINT ["manax-server"]
