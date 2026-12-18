# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] — 2026-12-18

### Changed

- `trino-rust-client` is taken from crates.io, version 0.13.0, instead of from
  Stackable's fork, whose changes are now released upstream.
- Over TLS, the hybrid post-quantum key exchange `X25519MLKEM768` is now offered
  first instead of last.
- Updated `stackable-odbc-core` to 0.1.2 and every locked dependency to its
  latest compatible version.

### Fixed

- With `Encoding` set, the driver now releases each spooled segment after
  reading it. The acknowledgement was sent with the wrong HTTP method and
  refused with `405 Method Not Allowed`, so segments stayed in object storage
  until the coordinator's `fs.segment.ttl` expired.
- With `Encoding` set, a spooled segment served by object storage is now
  verified against the platform's trust store as well as `Certificate`.
  `Certificate` alone was used before, which refused a storage endpoint with a
  publicly issued certificate. `TlsVerify=ca` now relaxes the hostname check for
  the coordinator only.
- With `Encoding` set, a spooled segment whose download is cut off is now
  retried, and the resulting error no longer contains the presigned URL.

## [0.3.0] — 2026-12-18

### Added

- The Power BI connector offers *OAuth 2.0 sign-in*: Power BI opens the
  identity provider's sign-in page, and the connector obtains an access token
  through the authorization code flow with PKCE and passes it to the driver as
  `AccessToken`. Power BI refreshes the token itself, so a report keeps working
  after the access token expires. Two new fields in the connection dialog,
  *OAuth issuer URL* and *OAuth client ID*, name the identity provider and the
  client registered there for Power BI; the endpoints are read from the
  issuer's OpenID Connect discovery document. Verified in Power BI Desktop
  against Keycloak. `connector/README.md` lists what the identity provider
  needs to be set up with.

### Changed

- **Breaking (Power BI connector only):** the connector's data source now
  includes the two OAuth fields, so Power BI treats a report built with an
  earlier connector version as a new data source and asks for its credentials
  once more. After they are entered the report opens and loads its data as
  before, including from the *Recent files* list. Opening such a report from
  *Recent files* before the credentials were re-entered failed with "Something
  went wrong — Value cannot be null. Parameter name: Non-null assertion
  failure". Instead, open each such report once through **File > Open >
  Browse** and enter the credentials when Power BI asks for them. The ODBC
  driver, DSNs and other ODBC applications are unaffected.
- `User` is now optional when an `AccessToken` (or its alias `Token`) is
  given. The token names the identity, as the login does under
  `ExternalAuthentication`, so `X-Trino-User` is left off and Trino takes the
  user from the token.

### Removed

- The Power BI connector no longer offers the *External authentication* and
  *External auth timeout (s)* advanced options. Power BI connects with
  `SQL_DRIVER_NOPROMPT`, under which the driver refuses the interactive browser
  login, so the option failed every time with "We couldn't authenticate with
  the credentials provided". The driver's `ExternalAuthentication` key is
  unchanged for applications that allow a prompt.

### Security

- Dependency update clearing 27 RustSec advisories in `rustls`, `quinn-proto`,
  `tokio` and `zstd` (via `trino-rust-client`). No driver behaviour changes.
- Dependency update to `serde_json` 1.0.157 and `url` 2.5.9, clearing
  RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659 and
  RUSTSEC-2026-0592.

## [0.2.0] — 2026-10-09

### Changed

- `timestamp with time zone` values are delivered as wall time in the session
  time zone instead of in UTC: `TimeZone=` when set, otherwise the
  coordinator's default, and whatever a later `SET TIME ZONE` chose. Power BI
  folds the value it showed back as a plain `TIMESTAMP` literal, which Trino
  reads in the session zone, so a DirectQuery slicer on such a column only
  selected its rows in a UTC session. Applications reading these columns see
  different values unless the session is UTC. `time with time zone` values
  follow the same zone, at its current offset because a time has no date, which
  is how Trino itself casts `TIME` to `TIME WITH TIME ZONE`.
- The Power BI connector reports that Trino cannot convert `TIME` to
  `TIMESTAMP` (`SQL_CONVERT_TIME` without `SQL_CVT_TIMESTAMP`). A DirectQuery
  slicer on a time column folded to a comparison against Power BI's base date,
  30 December 1899, while Trino anchors a cast time on the current date, so the
  report silently showed no rows. Power BI now refuses that fold with a visible
  error instead. The README describes a view-based workaround.

### Fixed

- `SQLGetTypeInfo` lists the plain type first among the rows that share a
  `DATA_TYPE`: `VARCHAR` for `SQL_WVARCHAR`, `TIME` for `SQL_TYPE_TIME` and
  `TIMESTAMP` for `SQL_TYPE_TIMESTAMP`, as the spec's "how closely the data type
  maps" ordering requires. The rows were sorted by name, so `SQL_WVARCHAR` led
  with `INTERVAL DAY TO SECOND`, and Power Query, which takes the first row as
  its `CAST` target, folded a DirectQuery slicer on a text column into
  `CAST(... AS INTERVAL DAY TO SECOND)`, which Trino rejected.
- The Power BI connector quotes text constants and doubles any `'` in them.
  Power Query hands the constant over unquoted, so a slicer value folded into
  `CAST(hello world as VARCHAR)` and failed. Together with the `SQLGetTypeInfo`
  fix above this makes DirectQuery slicers on text columns work, so the driver
  and the connector have to be upgraded together.
- `INTERVAL YEAR TO MONTH` and `INTERVAL DAY TO SECOND` columns read as text now
  return Trino's own rendering, the same text `CAST(... AS VARCHAR)` produces
  (`-1-0`, `0 00:00:00.500`). They were parsed into fields and re-rendered
  (`-1-00`, `0 00:00:00.5`), so a Power BI DirectQuery slicer on an interval
  column, which folds to `cast(col as VARCHAR) = '<shown value>'`, silently
  selected no rows. Reading these columns as `SQL_C_INTERVAL_*` still works:
  stackable-odbc-core now converts interval text to those C types.

## [0.1.2] — 2026-09-01

### Changed

The SBOMs now name their manufacturer, describe their subject and connect it to
the dependency graph. `metadata.manufacturer` carries the organisation and its
URL, `metadata.component` carries the version, description and licence, and the
subject declares a dependency on the root crate so a consumer walking the graph
from it reaches every component, the natively linked ones included. All of it is
read from `Cargo.toml`, which gains a `homepage` for the manufacturer URL.

Every `bom-ref` is now the component's own purl. Syft derived them from the
purls it first saw, so they kept the bare `pkg:cargo` form for the git and path
dependencies whose purls enrichment had rewritten, leaving the document
contradicting itself. The rewrite also gives the natively linked components a
`bom-ref`, which is what lets the graph reference them at all.

The SPDX documents now name the artifact they describe. They were named
`unknown` and described an unnamed placeholder package that syft's converter
synthesises; that placeholder is removed and its edges moved onto the artifact's
own package, which also leaves every remaining package carrying a declared
licence.

## [0.1.1] — 2026-08-06

### Fixed

A `TIME WITH TIME ZONE` value whose offset or hour field lies far outside a real
clock is now kept as text instead of being converted with wrapped arithmetic.
Both fields arrive as free-form text, so a number that no zone or clock could
hold still parses as an `i32`, and the conversion to minutes overflowed. Release
builds carry no overflow checks, so the driver reported a different time rather
than declining the value.

### Added

Fuzz targets for this driver's own parsers, in `fuzz/`: the JSON-to-value read
path, the Trino type-signature parsers, ODBC escape translation under the Trino
dialect, and the connection-string value parsing. They run as an
AddressSanitizer smoke test in CI. See `fuzz/README.md`.

## [0.1.0] — 2026-08-04

First release, so this section describes what the driver offers rather than
what changed.

### Added

**Querying.** An ODBC 3.80 driver for [Trino](https://trino.io) on Linux and
Windows. Queries, result sets fetched a row or an array at a time, bound
parameters singly and in batches, and the ODBC escape sequences `{fn ...}`,
`{d ...}` and `{oj ...}` translated into Trino SQL. Trino's types map to their
SQL equivalents, the parametric decimal, timestamp and interval types included.

**Metadata.** Catalogs, schemas, tables, columns, table types and table
privileges, so a tool can browse the data source instead of asking you to type
table names. `SQLDescribeParam` answers from Trino's `DESCRIBE INPUT` instead of
guessing, so a filter on a `decimal` column keeps its type.

**Authentication.** Username and password, a bearer token, a client certificate
for mutual TLS, and Trino's interactive OAuth 2.0 flow, which opens a browser
and picks up the token once the login completes. One login is shared across the
process, so an application opening ten connections opens one browser tab.
`SessionUser` runs statements as another user while you authenticate as
yourself, and `Roles` selects the authorisation role per catalog.

**TLS.** Three verification modes: full, certificate chain only, and none. The
middle one verifies against your CA while skipping the hostname check, which is
what a coordinator reached under an internal name needs.

**Transactions.** Turn autocommit off and the driver opens a Trino transaction
on the next statement, then commits or rolls back on request. A statement that
fails aborts the transaction, and the driver rolls back and reports that the
commit did not happen.

**Cancellation and timeouts.** `SQLCancel` from another thread asks the
coordinator to kill the query, so it stops consuming cluster time.
`SQL_ATTR_QUERY_TIMEOUT` covers fetching as well as execution, which is where a
Trino query spends its time.

**Large results.** Setting `Encoding` turns on Trino's spooling protocol. It is
off by default, and a coordinator that does not support it answers normally, so
enabling it cannot break a connection that already worked.

**Connection options.** 34 connection-string keys covering session properties,
resource estimates, extra credentials, client tags, proxies, time zone and
locale. Keys shared with Trino's JDBC driver take the same format, so a value
copied out of a JDBC URL works unchanged.

**Packaging.** Installers for Linux and Windows, a Windows dialog for creating a
data source, and a Power Query custom connector for Power BI that folds filters,
joins, grouping and row limits into the SQL it sends. Every release artifact
ships with a CycloneDX SBOM, is published alongside an SPDX document, and is
covered by `sha256sums.txt`.

### Known limitations

- Trino publishes no primary keys, foreign keys, indexes or stored procedures,
  so those lookups return no rows.
- The current catalog cannot be changed after connecting. Set `Catalog` in the
  connection string instead.
- `SQL_ATTR_MAX_ROWS` and `SQL_ATTR_MAX_LENGTH` are reported as unsupported
  rather than emulated.
- Only the `READ UNCOMMITTED` isolation level is offered, because it is the one
  every Trino catalog accepts.

[Unreleased]: https://github.com/stackabletech/stackable-odbc-trino/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/stackabletech/stackable-odbc-trino/releases/tag/v0.4.0
[0.3.0]: https://github.com/stackabletech/stackable-odbc-trino/releases/tag/v0.3.0
[0.2.0]: https://github.com/stackabletech/stackable-odbc-trino/releases/tag/v0.2.0
[0.1.2]: https://github.com/stackabletech/stackable-odbc-trino/releases/tag/v0.1.2
[0.1.1]: https://github.com/stackabletech/stackable-odbc-trino/releases/tag/v0.1.1
[0.1.0]: https://github.com/stackabletech/stackable-odbc-trino/releases/tag/v0.1.0
