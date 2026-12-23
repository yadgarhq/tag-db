# tag-db

The `tag` module's **`-db` twin**: the only writer of the estate-wide tag
vocabulary, serving `yadgar.tag.v1.TagDbService` over gRPC. Only `tag` calls it
(D4). It holds no business rules — the boundary is the job.

Decisions in [`yadgarhq/docs`](https://github.com/yadgarhq/docs): D4 (the twin as
connection concentrator), D5 (one call, one transaction), D7 (capabilities, not
SQL dialects), D51 (one vocabulary behind `ResolveTags`), D69 (the probe), D70
(how the protos get here). The build plan is `plans/the-tag-module.md`.

## What this release serves

Stages S3, S4 and S5 of the plan: the skeleton, the schema, the seed, and all
seven `TagDbService` RPCs.

| RPC            | What it does                                                                                                                                 |
| -------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `ResolveTags`  | Names to the ids a record stores (ADR-1796): exact, alias, retired or proposed row, then prefix, else PROPOSED. Counts each use; keyed (D9). |
| `BatchGetTags` | Ids to rows, with each alias's target (ADR-1796). Unknown ids are listed, not refused.                                                       |
| `ExpandTags`   | Names to alias-expanded id sets for filters (ADR-1799, OR9 (a)).                                                                             |
| `ListTags`     | Keyset pages by id, an optional status filter; `page_size` 0 means 50, above 500 means 500.                                                  |
| `PromoteTag`   | PROPOSED, RETIRED or ALIAS to CANONICAL; on an ALIAS it clears `canonical_urn`. A CANONICAL row at the right version is left as it is.       |
| `AliasTag`     | PROPOSED, CANONICAL or RETIRED to ALIAS of a CANONICAL target. Refused for a reserved source or one that an alias points at.                 |
| `RetireTag`    | PROPOSED or CANONICAL to RETIRED. Refused for a reserved tag or one that an alias points at.                                                 |

Every transaction runs at READ COMMITTED. A writing `ResolveTags` claims its key
first (`yadgar-store`'s claim unit, ADR-1620), then counts each name in ascending
byte order, and runs again up to three times on a deadlock before it answers
`UNAVAILABLE`. A usage count moves neither `version` nor `updated_at`. Every pool
acquire is bounded by the caller's `grpc-timeout` (ADR-1019).

A curation call is a compare-and-set on `expect_version`: it claims its key
first, locks its rows (`FOR UPDATE`, one row per statement, in ascending byte
order of the name, the order `ResolveTags` uses), checks them, and moves
`version`, `updated_at` and `updated_by`. A stale version answers
`FAILED_PRECONDITION` `VERSION_MISMATCH: ...`; an id or target no row has
answers `NOT_FOUND` `UNKNOWN_TAG: ...` (ADR-1795). Every other refusal carries
no reason token.

| Migration | Name                 | What it does                                                                                                              |
| --------- | -------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| 1         | `create_tag`         | The vocabulary: `Meta` columns, unique binary-collated `name` with a `CHECK` (`[a-z0-9.:-]`, 1-64), `canonical_urn` index |
| 2         | `tag_write_claim`    | The idempotency claim table, in `yadgar-store`'s claim-unit shape (ADR-1620); `idem_key` is `VARCHAR(288)`                |
| 3         | `seed_reserved_tags` | `feedback`, `decision`, `agent-prompt` and the prefix `ledger-` (ADR-1624), CANONICAL and reserved                        |

Seeded rows are owned by `yadgar_store::SYSTEM_USER_ID` (ADR-1623) in the
`yadgarhq/docs` project (ADR-1795). Each id is `yadgar:tag:<uuidv5>` over the
namespace in `src/seed.rs` and the name (D35, D86). Migrations are appended,
never edited; `tests/migrations_frozen.rs` pins each digest.

## The protos are vendored, not fetched

`proto/` is a **subset** of [`yadgarhq/proto`](https://github.com/yadgarhq/proto),
exported at the tag in `PROTO_VERSION` for the packages in `PROTO_PATHS`. Buf
closes the import graph itself, so listing `yadgar/tag/v1` also brings
`yadgar/common/v1`.

```bash
make proto      # refresh from the pin — the only sanctioned way to change proto/
```

CI re-runs that export and **fails on any difference**. Vendoring is normally skew
waiting to happen and is defensible here only because that check exists.

## Boot order is a decision, not wiring

Probe → migrate → serve, and the process does not listen until all three succeed.

A capability gap is a boot failure (D7), and the probe runs before the pool is
declared ready (D69) so a failure is a crash-loop rather than a pod that accepts
traffic and fails queries. Under D68 the second shape is worse than useless: a pod
that starts and then errors is one the autoscaler adds replicas around.

This module requires `transactions` and `row-locking` — **not** vector or
full-text. It is an addressed module (D10); requiring either would make it refuse
to boot on an engine that serves it perfectly well.

## Installing

Install tag-db from the published OCI chart: `helm install tag-db oci://ghcr.io/yadgarhq/charts/tag-db --version <version>`. The release pins that chart to the image digest.

A checkout of `chart/` renders `image.tag: latest`, a moving tag. Use a checkout for development only.

## Local development

```bash
podman run -d --name tagdb -e MARIADB_ROOT_PASSWORD=probe -e MARIADB_DATABASE=probe \
  -p 3306:3306 mariadb:11.8
export YADGAR_TEST_DSN='mysql://root:probe@127.0.0.1:3306/probe'
cargo test
```

`protoc` must be on `PATH` — types are generated from the contract, never
hand-written (D16). The `rust-build` base image carries it; on NixOS,
`nix-shell -p protobuf`.

The tests **panic** rather than skip without `YADGAR_TEST_DSN`. A contract suite
that quietly passes with no engine behind it proves nothing, which is the state
this repository's dependency was in before D69.

## Configuration

| variable                                                        | required? — and what the chart renders                                                        |                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| --------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `DB_HOST` / `DB_PORT` / `DB_NAME` / `DB_USER`                   | required — from `database.host` / `.port` / `.name` / `.user`                                 |                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `DB_PASSWORD_FILE`                                              | required — `/var/run/secrets/tag-db/password`                                                 | a mounted Secret the operator issued (D58) — never an env var                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `DB_MAX_CONNECTIONS` / `REPLICAS` / `DB_ENGINE_MAX_CONNECTIONS` | required — from `database.maxConnections`, the replica count, `database.engineMaxConnections` | the product is checked at boot and refused if it would exhaust the engine (D4)                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `DB_MIGRATION_LOCK_TIMEOUT_SECONDS`                             | required — from `database.migrationLockTimeoutSeconds`                                        | seconds a replica waits for another replica's migration lock; range 1..590 (`chart/values.schema.json`). Absent, empty, not a whole number or below 1 refuses the boot, naming the variable and the chart key (ADR-0569, ADR-0837)                                                                                                                                                                                                                                                                           |
| `DB_ACQUIRE_TIMEOUT_SECONDS`                                    | required — from `database.acquireTimeoutSeconds`                                              | seconds the pool waits for a free connection; range 1..13, kept below the caller's 14s request timeout (ADR-1006). Absent, empty or not a whole number refuses the boot, naming the variable and the chart key (ADR-0569, ADR-0837)                                                                                                                                                                                                                                                                          |
| `DB_IDLE_TIMEOUT_SECONDS`                                       | required — from `database.idleTimeoutSeconds`                                                 | seconds an idle connection is kept before the pool closes it; minimum 1 (`chart/values.schema.json`). Absent, empty or not a whole number refuses the boot, naming the variable and the chart key (ADR-0569, ADR-0837)                                                                                                                                                                                                                                                                                       |
| `DB_MAX_LIFETIME_SECONDS`                                       | required — from `database.maxLifetimeSeconds`                                                 | seconds before the pool retires a connection however busy it is; minimum 1 (`chart/values.schema.json`). Absent, empty or not a whole number refuses the boot, naming the variable and the chart key (ADR-0569, ADR-0837)                                                                                                                                                                                                                                                                                    |
| `DB_ENGINE_OPERATOR_RESERVE`                                    | required — from `database.engineOperatorReserve`                                              | connections kept back for an operator in the headroom check of D4; minimum 1, and `store` refuses zero at boot (ADR-0849). Absent, empty or not a whole number refuses the boot, naming the variable and the chart key (ADR-0569, ADR-0837)                                                                                                                                                                                                                                                                  |
| `DB_SSL_CA_FILE`                                                | optional — rendered only when `database.sslCaSecret` names a Secret                           | the certificate authority `verify_identity` checks the engine's certificate against. Unset means sqlx's own trust store — the PUBLIC web roots, which sign no operator-issued, RDS or Aurora certificate — so `verify_identity` against a privately-signed engine is refused without this. Setting it WIDENS the trust set rather than replacing it: sqlx seeds the public roots first and appends this file, which is why a CA alone never made `verify_ca` safe. Inert under the three non-verifying modes |
| `DB_SSL_MODE`                                                   | required — from `database.sslMode`                                                            | how TLS is negotiated to the engine, for BOTH D7's boot probe and the serving pool: `disabled`, `preferred`, `required`, `verify_identity`. An unrecognised value refuses the boot, and so does a `DB_REQUIRE_TLS` left over from before this key replaced it. `verify_ca` still PARSES — the refusal above lists it — but no connection can be built with it: it named a check sqlx does not perform, so `store` refuses it at boot and the process exits naming `verify_identity`                          |
| `LISTEN`                                                        | required — `0.0.0.0:50051`, matching the chart's `containerPort`                              |                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `LISTEN_MAX_CONCURRENT_STREAMS`                                 | required — `server.limits.maxConcurrentStreams` (256)                                         | HTTP/2 streams per connection; range 1..10000 (ADR-1006)                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `LISTEN_KEEPALIVE_INTERVAL_SECS`                                | required — `server.limits.keepaliveIntervalSeconds` (30)                                      | range 1..3600                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `LISTEN_KEEPALIVE_TIMEOUT_SECS`                                 | required — `server.limits.keepaliveTimeoutSeconds` (10)                                       | range 1..600, and below the interval; the chart refuses a pair that is not                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `LISTEN_MAX_HEADER_LIST_BYTES`                                  | required — `server.limits.maxHeaderListBytes` (16384)                                         | range 1024..1048576                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `LISTEN_MAX_CONNECTION_AGE_SECS`                                | required — `server.limits.maxConnectionAgeSeconds` (1800)                                     | range 1..86400; seconds a connection lives before GOAWAY. Read by yadgar-lifecycle from v0.4.0 on, ignored by older releases                                                                                                                                                                                                                                                                                                                                                                                 |

## The Service is headless, deliberately

A normal Service balances at L4, and a gRPC client holds one long-lived HTTP/2
connection — so it would pin to a single pod and leave the rest idle.
`clusterIP: None` publishes every pod address and the client balances across them
(D23).

## Releases

The first release, `v0.1.0`, is cut by the release App from the first merge
that carries a readable Changelog (yaadgaar 1105). Every later version is derived
from the Changelog of each merge.
