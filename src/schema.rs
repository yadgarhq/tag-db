//! This module's migrations. `yadgar-store` runs them; it never holds them (D7).
//!
//! Migrations are APPENDED, never edited. A store that has applied version 1
//! never applies it again, and `yadgar-store` refuses to boot when an applied
//! migration's bytes changed, so `tests/migrations_frozen.rs` pins each digest.
//!
//! One function each rather than one list of literals: a migration is an
//! independent, immutable unit, and giving each a name puts its reasoning next
//! to its SQL.

use yadgar_store::migrate::{Migration, MigrationError, MigrationSet};

pub fn migrations() -> Result<MigrationSet, MigrationError> {
    MigrationSet::new(vec![
        create_tag(),
        tag_write_claim(),
        seed_reserved_tags(),
        exact_tag_ids(),
        exact_envelope_and_name(),
    ])
}

/// The vocabulary (D51): one row per name.
///
/// The `Meta` envelope columns are task-db's. `name` is unique, a departure
/// from D42 that D86 records: in a vocabulary the name is the lookup key. The
/// `id` stays the identity every reference uses (`canonical_urn`, curation).
///
/// **`name` IS `utf8mb4_bin`.** Under the default `utf8mb4_uca1400_ai_ci`
/// collation `REGEXP` folds case, so `Foo` would pass the CHECK, and the
/// unique key would treat `decision` and `Decision` as one name. Binary
/// collation makes both exact. (Migration 5 moves it to `utf8mb4_nopad_bin`:
/// `utf8mb4_bin` pads.)
///
/// **THE CHARSET IS `[a-z0-9.:-]`.** ADR-1624: "The tag charset stays
/// `[a-z0-9._:-]`, at most 64 characters. No underscore is allowed." The
/// bracket expression as written lists `_`; the sentence after it and the S3
/// criterion (`_anchor` is refused) exclude it, so the CHECK does.
///
/// **NO `$` ANCHOR.** PCRE's `$` also matches before a final newline, so
/// `^[a-z0-9.:-]+$` accepts `decision\n`. The CHECK instead refuses any
/// character outside the set, and `CHAR_LENGTH` bounds the length.
///
/// `canonical_urn` carries an index of its own: `ExpandTags` reads every alias
/// of a target through it (ADR-1799).
///
/// `usage_count` changes no `version` (D8 carve-out): `version` guards the
/// curator's compare-and-set on `status` and `canonical_urn`.
fn create_tag() -> Migration {
    Migration {
        version: 1,
        name: "create_tag".into(),
        sql: "CREATE TABLE tag (
                  id             VARCHAR(96)  NOT NULL PRIMARY KEY,
                  version        BIGINT UNSIGNED NOT NULL DEFAULT 1,
                  project_id     VARCHAR(255) NOT NULL,
                  owner_user_id  VARCHAR(64)  NOT NULL,
                  team_id        VARCHAR(64)  NOT NULL DEFAULT '',
                  visibility     TINYINT      NOT NULL,
                  created_by     VARCHAR(64)  NOT NULL,
                  updated_by     VARCHAR(64)  NOT NULL,
                  created_at     TIMESTAMP    NOT NULL DEFAULT CURRENT_TIMESTAMP,
                  updated_at     TIMESTAMP    NOT NULL DEFAULT CURRENT_TIMESTAMP
                                              ON UPDATE CURRENT_TIMESTAMP,
                  deleted_at     TIMESTAMP    NULL DEFAULT NULL,
                  name           VARCHAR(64)  CHARACTER SET utf8mb4
                                              COLLATE utf8mb4_bin NOT NULL,
                  status         TINYINT      NOT NULL,
                  canonical_urn  VARCHAR(96)  NULL DEFAULT NULL,
                  usage_count    BIGINT UNSIGNED NOT NULL DEFAULT 0,
                  is_prefix      BOOL         NOT NULL DEFAULT FALSE,
                  is_reserved    BOOL         NOT NULL DEFAULT FALSE,
                  UNIQUE KEY uq_tag_name (name),
                  KEY ix_tag_canonical_urn (canonical_urn),
                  CONSTRAINT ck_tag_name CHECK (
                      CHAR_LENGTH(name) BETWEEN 1 AND 64
                      AND NOT name REGEXP '[^a-z0-9.:-]'
                  )
              ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
            .into(),
    }
}

/// The idempotency claim table, in the shape `yadgar-store`'s claim unit reads
/// and writes (S1, ADR-1620: "Every new -db uses that unit and does not copy
/// it").
///
/// - `idem_key` is `VARCHAR(288)`: task-db's 255 for the writer's own key,
///   plus 33 for a `<module>:` prefix of at most 32 characters and the colon
///   (ADR-1643), so a writer can pass any key its own store accepts.
/// - The three key columns are `utf8mb4_bin`, as the unit's contract says
///   (migration 4 moves them to `utf8mb4_nopad_bin`: `utf8mb4_bin` pads): a
///   case- or accent-folding collation lets two distinct keys match one row
///   and replay its response.
/// - `response` is a `BLOB`, not task-db's `VARBINARY(4096)`: a `ResolveTags`
///   answer of 32 entries, each two names of up to 64 characters and a
///   96-character id, can pass 4 KiB.
/// - `request_fingerprint` exists from the first migration (D9 as amended).
fn tag_write_claim() -> Migration {
    Migration {
        version: 2,
        name: "tag_write_claim".into(),
        sql: "CREATE TABLE tag_write (
                  project_id          VARCHAR(255) NOT NULL,
                  user_id             VARCHAR(64)  NOT NULL,
                  idem_key            VARCHAR(288) NOT NULL,
                  rpc                 VARCHAR(32)  NOT NULL,
                  response            BLOB         NOT NULL,
                  request_fingerprint BINARY(32)   NULL DEFAULT NULL,
                  caller_fingerprint  BINARY(32)   NULL DEFAULT NULL,
                  created_at          TIMESTAMP    NOT NULL DEFAULT CURRENT_TIMESTAMP,
                  PRIMARY KEY (project_id, user_id, idem_key)
              ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin"
            .into(),
    }
}

/// The reserved seed set (ADR-1624), CANONICAL (status 1) and reserved, with
/// ORG visibility (3). Values are literals; `crate::seed` declares the same
/// ones for Rust and `tests/seed.rs` holds the two equal.
///
/// - Owner and creator: `yadgar_store::SYSTEM_USER_ID` (ADR-1623, ADR-1795 OR4).
/// - Project: the `yadgarhq/docs` project id (ADR-1795 OR5),
///   `seed::YADGARHQ_DOCS_PROJECT_ID`.
/// - Ids: UUIDv5 over `seed::TAG_NAMESPACE` and the name (D35, D86).
fn seed_reserved_tags() -> Migration {
    Migration {
        version: 3,
        name: "seed_reserved_tags".into(),
        sql: "INSERT INTO tag
                  (id, project_id, owner_user_id, visibility, created_by, updated_by,
                   name, status, is_prefix, is_reserved)
              VALUES
                  ('yadgar:tag:adec7a3d-c61b-5cf3-8740-a5de7d98fcf0',
                   'yadgar:project:01a14eab-0b9f-73b8-9f29-2b32d170b01b',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001', 3,
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'feedback', 1, FALSE, TRUE),
                  ('yadgar:tag:7c290f69-dc22-5287-bd8f-4d4e063672ef',
                   'yadgar:project:01a14eab-0b9f-73b8-9f29-2b32d170b01b',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001', 3,
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'decision', 1, FALSE, TRUE),
                  ('yadgar:tag:614266b6-6136-5228-a2d2-4df975738a3e',
                   'yadgar:project:01a14eab-0b9f-73b8-9f29-2b32d170b01b',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001', 3,
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'agent-prompt', 1, FALSE, TRUE),
                  ('yadgar:tag:de296bea-af88-543f-9c15-63e57e562837',
                   'yadgar:project:01a14eab-0b9f-73b8-9f29-2b32d170b01b',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001', 3,
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'yadgar:user:01938a6e-2c00-7000-8000-000000000001',
                   'ledger-', 1, TRUE, TRUE)"
            .into(),
    }
}

/// Tag ids and claim keys compare byte for byte.
///
/// Migration 1 left `tag.id` and `tag.canonical_urn` on the server's default
/// collation, `utf8mb4_uca1400_ai_ci`, which folds case and accents and
/// ignores trailing spaces. A case-variant or trailing-space id then matched a
/// stored row: a curation call could act on it.
///
/// Migration 2 put `tag_write`'s key columns on `utf8mb4_bin`, which is PAD
/// SPACE in MariaDB: `'k9 '` equals `'k9'`, so two distinct keys shared one
/// claim and the second call replayed, or was refused for, the first one's
/// request. The primary key `(project_id, user_id, idem_key)` is kept; only
/// its columns' collation changes.
///
/// **`utf8mb4_nopad_bin`, NOT `utf8mb4_bin`.** The NO PAD binary collation
/// compares the bytes and nothing else.
///
/// Every stored id is a `yadgar:tag:<uuid>` minted in lower case (UUIDv7 by
/// `ResolveTags`, the seed's UUIDv5 literals), so no stored value changes and
/// the primary key stays unique. Two claim keys equal under PAD SPACE were one
/// row, so the claim key stays unique too.
fn exact_tag_ids() -> Migration {
    Migration {
        version: 4,
        name: "exact_tag_ids".into(),
        sql: "ALTER TABLE tag
                  MODIFY id            VARCHAR(96) CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY canonical_urn VARCHAR(96) CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NULL DEFAULT NULL;
              ALTER TABLE tag_write
                  MODIFY project_id    VARCHAR(255) CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY user_id       VARCHAR(64)  CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY idem_key      VARCHAR(288) CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL"
            .into(),
    }
}

/// **THE ENVELOPE REFERENCES AND THE NAME COMPARE BYTE FOR BYTE** (ADR-1808,
/// yaadgaar #1492; the same class as task-db's migration 12, project-db's
/// migration 10 and iam-db's migration 24).
///
/// Migration 4 moved the ids and the claim keys. Migration 1 left the five
/// `Meta` envelope references, `project_id`, `owner_user_id`, `team_id`,
/// `created_by` and `updated_by`, on the server default
/// `utf8mb4_uca1400_ai_ci`, which is PAD SPACE and folds case and accents, and
/// `name` on `utf8mb4_bin`, which is PAD SPACE: `WHERE name = 'decision '`
/// found the `decision` row. Each keeps its type, nullability and default.
///
/// **`name` MOVES though ADR-1808 allows it `utf8mb4_bin`.** The CHECK keeps a
/// space out of the column but not out of a comparison, and `name` is the
/// lookup key of `ResolveTags` and `ExpandTags`. It is an exact key, so it
/// takes the same collation as every other key here. `REGEXP` stays
/// case-sensitive under either binary collation, so the CHECK means what it
/// meant.
///
/// **WHAT STAYS:** `tag_write.rpc`, one of this crate's RPC-name literals.
/// `yadgar-store`'s claim unit reads it back and compares it in Rust, byte for
/// byte; no SQL compares it. So `tag_write` is not copied.
///
/// **NO DUPLICATE CAN APPEAR.** Every value the old collations held apart, the
/// new one holds apart too. Values they called equal were already one row in
/// `uq_tag_name`, so it stays unique.
///
/// **NO ROW CAN FAIL IT.** `tag` has no foreign key, and `uq_tag_name` only
/// gets stricter. MariaDB 11.8.9 makes the change without copying the table:
/// the five envelope columns in place, `name` with an index rebuild
/// (`NOCOPY`). Neither re-validates `ck_tag_name`; every stored name passed it
/// when written, under a binary collation too. `MIGRATION_NOTES.md` carries
/// informational queries, not a gate.
///
/// **SAFE TO RE-RUN, SO NO GUARD.** A MODIFY to the definition a column already
/// has succeeds again, so a boot that stopped before the ledger recorded 5
/// re-applies it cleanly.
///
/// **THE ARGOCD GATE HOLDS THIS RELEASE.** E4 (ADR-1099) admits no `ALTER
/// TABLE ... MODIFY`, so the pin that carries this needs a hand pin with a
/// NEEDS-HUMAN ack.
fn exact_envelope_and_name() -> Migration {
    Migration {
        version: 5,
        name: "exact_envelope_and_name".into(),
        sql: "ALTER TABLE tag
                  MODIFY project_id    VARCHAR(255) CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY owner_user_id VARCHAR(64)  CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY team_id       VARCHAR(64)  CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL DEFAULT '',
                  MODIFY created_by    VARCHAR(64)  CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY updated_by    VARCHAR(64)  CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL,
                  MODIFY name          VARCHAR(64)  CHARACTER SET utf8mb4
                                       COLLATE utf8mb4_nopad_bin NOT NULL"
            .into(),
    }
}
