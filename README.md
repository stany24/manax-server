# Manax server

Manax is a self-hosted server for your comics and manga collection, with a desktop client to read, upload and manage
it. This is the server: it stores the series, their chapters and every user's reading progress, and serves them to
the [Manax client](https://git.stan-gouvernon.ch/Stany24/manax-client), to OPDS reading apps and to a read-only web
UI.

Manax needs a computer: setting it up, managing it and adding series are done from the desktop client (Linux, Windows,
macOS). There is no mobile app; phones and tablets read through an OPDS app or the web UI.

> [!NOTE]
> Manax is in beta. It is used day to day, but formats and the API may still change between releases. Keep a backup
> of your data.

**New to Manax? Start here.** Run this server, then install the
[client](https://git.stan-gouvernon.ch/Stany24/manax-client) on your computer, and add a
[backup server](https://git.stan-gouvernon.ch/Stany24/manax-backup) if you want one.

| Repository | What it is |
| --- | --- |
| [manax-server](https://git.stan-gouvernon.ch/Stany24/manax-server) | The server (this repository): an HTTP API on SQLite. |
| [manax-client](https://git.stan-gouvernon.ch/Stany24/manax-client) | The desktop client for Linux, Windows and macOS. |
| [manax-backup](https://git.stan-gouvernon.ch/Stany24/manax-backup) | An optional backup server the main server copies its data to. |
| [manax-library](https://git.stan-gouvernon.ch/Stany24/manax-library) | The code they share: the API's data types and its client, for developers. |

## What it does

- Libraries (groups of series, to browse them), series, chapters, tags, and each user's reading progress and history.
- Save points: the folders of the server where the series files are stored, on one disk or several.
- Users with roles (owner, admin, user) and fine-grained permissions; age ratings to hide series from some users.
- Live updates: every client follows the changes as they happen.
- An OPDS 1.2 catalog at `/opds/v1.2/catalog` for e-readers and reading apps on phones.
- Optional features, off until the owner turns them on: ranks and a tier list, volumes, people and credits, related
  series, banners, user categories, age ratings, special chapters (the bonus scenes of a volume or a season, listed
  among the numbered chapters), automatic and reported issues, metadata from
  [source plugins](https://git.stan-gouvernon.ch/Stany24/manax-sources) (AniList, MangaDex, MangaUpdates), and a
  read-only web UI at `/web`.
- Copies to a [backup server](https://git.stan-gouvernon.ch/Stany24/manax-backup), with hourly snapshots.

### Adding your collection

The server does not scan folders. It only knows the chapters sent to it through the client, which prepares them first,
since the server converts nothing: folders of images, CBZ/ZIP or CBR/RAR archives on your computer are converted to
the server's formats, then uploaded, a whole folder of series at once if you like. By default pages are stored as WebP
at quality 94, at most 800 px wide, which can look soft on high-resolution screens. **Choose the format, quality and
widths before the first upload** (Server settings › Storage, up to 8000 px): pages already stored are never converted
again, short of replacing each chapter. The client's
[upload guide](https://git.stan-gouvernon.ch/Stany24/manax-client#uploading) tells which folders it expects and how
images are converted. Coming from Komga, the client can import your Komga library instead.

The server lists only what was uploaded: files copied into a save point by hand are not listed. Keep nothing else in
a save point.

## Running with Docker

The image is published for x86_64 and ARM64 as `git.stan-gouvernon.ch/stany24/manax-server`, tagged with each
release's version (see the [releases](https://git.stan-gouvernon.ch/Stany24/manax-server/releases) for the latest one
and its notes) and `latest`. Put this in a `compose.yaml`:

```yaml
services:
  manax-server:
    image: git.stan-gouvernon.ch/stany24/manax-server:0.4.0
    ports:
      - "5246:5246"
    stop_grace_period: 40s
    volumes:
      - manax-data:/data

volumes:
  manax-data:
```

Then start it beside that file:

```sh
docker compose up -d
```

The server then listens on port 5246, and keeps its database, settings and logs in the `manax-data` volume. The
database is created on the first start.

Then open the client and enter the server's address, for example `http://your-server:5246`. On a new server the client
asks you to create the owner account.

> [!WARNING]
> Until the owner account exists, whoever reaches the server first can create it and own the server. Create it before
> the server can be reached from outside your network.

### Building the image

To build the image yourself instead: it builds against the shared library, so clone both repositories side by side,
at the same release tag. The `compose.yaml` of this repository builds it:

```sh
VERSION=v0.4.0
git clone --branch $VERSION https://git.stan-gouvernon.ch/Stany24/manax-library.git
git clone --branch $VERSION https://git.stan-gouvernon.ch/Stany24/manax-server.git
cd manax-server
docker compose up -d --build
```

The first build compiles the server in Docker and takes several minutes.

### First steps

Once the owner account exists (the client asks for the save point and the features by itself):

1. **Create a save point.** The client asks for one first: no series can be added before. With Docker, mount its
   folder into the container first (see [Save points](#save-points)).
2. **Choose how pages are stored** in Server settings › Storage (format, quality, widths): this applies to every
   upload from then on, and stored pages are not converted again.
3. **Turn on the optional features** you want; you can change them later in Server settings › Features.
4. **Create libraries** in Server settings › General, to group your series (manga, comics…). A library only sorts
   series for browsing; it has nothing to do with where their files are, which is the save points' business. A
   series in no library shows only among the newest on the home page, so give each series one (from its page, Edit).
5. **Add series**: upload them from the client's upload page, which can create each series from its folder, create
   one by hand with "New serie" on the home page, or import from Komga.
6. **Create the other users** on the Users page.

### Accounts

The owner has every right, and alone manages save points, limits, the backup and metadata sources. The owner and
admins create the other accounts from the client's Users page; there is no sign-up. Each user can only manage users of
a lower role.

There is no way yet to recover a lost owner password: keep it safe.

### Save points

A save point is a folder of the server where series files are stored. You create them from the client; new series go
to the one whose disk is the least full. Removing a save point moves its series to the others, and is refused when they
do not have the space.

With Docker, the path you enter in the client is the path **inside the container**. Bind mount each folder at a path
of your choice, and let the server's user (uid 1654) write to it. In `compose.yaml`:

```yaml
    volumes:
      - manax-data:/data
      - type: bind
        source: /path/to/your/save-point
        target: /media/save-point
```

```sh
sudo chown -R 1654:1654 /path/to/your/save-point
```

Then enter `/media/save-point` in the client.

### Behind a reverse proxy (HTTPS)

The server speaks plain HTTP. To reach it from the internet, put it behind a reverse proxy that serves HTTPS (Caddy,
nginx, Traefik…), and in the proxy:

- pass WebSocket upgrades on `/notificationHub` (the client's live updates) and `/web/push` (the web UI's);
- allow request bodies as large as the chapter upload limit (300 MB by default, set in the client; nginx's
  `client_max_body_size` is 1 MB unless raised), and uploads that take up to 30 minutes.

Sign-in lockouts and rate limits work per client address, read from `X-Forwarded-For` only when the proxy is trusted.
Only loopback is trusted by default. With Docker, even a proxy on the same machine connects from the Docker network
(often `172.16.0.0/12`), so set `MANAX_KNOWN_NETWORKS` or `MANAX_KNOWN_PROXIES` to the proxy's network or address.

OPDS uses HTTP Basic auth, which sends the password with every request: use it over HTTPS only.

## Running without Docker

Each [release](https://git.stan-gouvernon.ch/Stany24/manax-server/releases) has the `manax-server` program for
Linux, x86_64 and ARM64. It needs glibc 2.38 or newer (Debian 13, Ubuntu 24.04 or later)
and SQLite (`libsqlite3-0` on Debian and Ubuntu). On older systems, use Docker. Its settings are under
[Configuration](#configuration).

## Configuration

The server reads its configuration from environment variables:

| Variable | Default | Meaning |
| --- | --- | --- |
| `MANAX_DATA_DIR` | `data` (`/data` in the image) | Database (`manax.db`), settings and logs. |
| `MANAX_LISTEN` | `0.0.0.0:5246` | Address and port to listen on. |
| `MANAX_KNOWN_PROXIES` | none | Reverse proxies whose `X-Forwarded-For` header is trusted, comma-separated addresses. |
| `MANAX_KNOWN_NETWORKS` | none | The same as networks in CIDR notation, such as `172.16.0.0/12`. |
| `RUST_LOG` | `info` | Log level of the console and log files (`debug`, `warn`…). |
| `MANAX_ENVIRONMENT` | none | `Development` serves the OpenAPI document at `/openapi/v1.json` and its docs at `/scalar`. |

Only list proxies you control: a trusted address can claim to be any client. In `compose.yaml`:

```yaml
    environment:
      MANAX_KNOWN_NETWORKS: 172.16.0.0/12
```

Everything else is set from the client and stored in the data folder (`settings.json`, `limits.json`,
`features.json`); change them from the client rather than by hand. Logs are in `logs/` of the data folder, each day
twice: `logs.<date>.txt`, and `anonymized-logs.<date>.txt`, the one to attach to a bug report: it hides titles,
paths and addresses. Error messages are written as they are and may still hold some, so read it before posting it.

## Backups and upgrades

Without a backup server, stop the server, then copy the data folder (the `manax-data` volume) and every save point.
Copying `manax.db` while the server runs can give a broken copy.

To upgrade, back up first, then set the image's tag in `compose.yaml` to the new release (`0.4.0`, for example) and
run `docker compose up -d` again. If you build the image yourself, check out the new release tag in both repositories
(`git fetch --tags && git checkout v0.4.0`) and run `docker compose up -d --build` again. Each release's notes are on
the [releases](https://git.stan-gouvernon.ch/Stany24/manax-server/releases) page. The database is migrated on start.
Use the client of the same release: the four repositories are released together under the same version, and nothing
checks that client and server match.

## Building from source

You need a recent stable Rust toolchain and SQLite's development files (`libsqlite3-dev` on Debian and Ubuntu), with
`manax-library` cloned beside this repository:

```sh
cargo build --release
MANAX_DATA_DIR=./data ./target/release/manax-server
```

`cargo test` runs the test suite.

## Contributing

Bug reports, ideas and pull requests are welcome on the GitHub mirror of the repository they concern:
[server](https://github.com/stany24/manax-server/issues), [client](https://github.com/stany24/manax-client/issues),
[backup](https://github.com/stany24/manax-backup/issues) or
[library](https://github.com/stany24/manax-library/issues). Pull requests are merged by hand into the main repository,
which the mirror follows.

When reporting a bug, attach the anonymized log of the day, after reading it (see [Configuration](#configuration)).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
The licenses of the third-party software built into the server are in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you,
as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
