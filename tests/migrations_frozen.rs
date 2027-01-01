//! Every migration tag-db has shipped stays byte for byte as it shipped
//! (the rule task-db learned in yaadgaar #488 and #249).
//!
//! `yadgar-store` records a SHA-256 of each applied migration's exact bytes and
//! refuses to boot when a recorded digest differs from the binary's. So a
//! cosmetic edit to an applied migration (a re-indent, a move to another
//! module, a change to a `format!` constant its SQL is built from) reaches no
//! deployed store as new SQL and instead stops every one of them booting.
//!
//! The digests are of each migration's SQL as the PR that added it shipped it. They are literals, never derived at run time. The
//! comparison uses `Migration::checksum`, the same function the boot check
//! calls, so this test and the boot refusal cannot disagree about what a digest
//! is.

use yadgar_tag_db::schema;

const FROZEN: [(u64, &str, &str); 5] = [
    (
        1,
        "create_tag",
        "91e93d736d323969c5d7d460053019b7580ab2292190827a554dbe28f4c0257b",
    ),
    (
        2,
        "tag_write_claim",
        "294a34649fb93b8c3c25c7d95eb576a2a546070a29cdb74498090db59f9b6894",
    ),
    (
        3,
        "seed_reserved_tags",
        "3a473130c89abee21da6907ad43dee250e39dfcd7785298aeb62ca92cba52bfb",
    ),
    (
        4,
        "exact_tag_ids",
        "24bda8aede0dc126d0097c480d14f0bddec30ea931ca4d21568d6959af45cc62",
    ),
    (
        5,
        "exact_envelope_and_name",
        "04ee4e0727d8ccf98e82c545791db2606037220dae9534e0c8f0b891b6d9eb8c",
    ),
];

#[test]
fn every_shipped_migration_is_unchanged() {
    let set = schema::migrations().expect("set");
    let all: Vec<_> = set.pending_after(0).collect();
    for (version, name, digest) in FROZEN {
        let m = all
            .iter()
            .find(|m| m.version == version)
            .unwrap_or_else(|| panic!("migration {version} is gone"));
        assert_eq!(m.name, name, "migration {version} was renamed");
        assert_eq!(
            m.checksum(),
            digest,
            "migration {version} ({name}) was edited"
        );
    }
}

#[test]
fn the_set_holds_exactly_the_frozen_migrations() {
    // A new migration is added here deliberately, with its digest, in the PR
    // that adds it. Forgetting to is the failure this assertion names.
    let set = schema::migrations().expect("set");
    let expected: Vec<u64> = FROZEN.iter().map(|(v, _, _)| *v).collect();
    assert_eq!(set.versions(), expected);
}
