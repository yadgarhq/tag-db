//! The reserved-tag seed: what migration 3 writes, declared once for Rust.
//!
//! A migration is checksummed SQL, so it cannot import these constants; it
//! carries the same values as literals, and `tests/seed.rs` holds the two equal.

/// The project every seeded row belongs to (ADR-1795, OR5 (b)): the
/// `yadgarhq/docs` project id, never its name (ADR-1781, ADR-1784).
///
/// Taken from the project registry when S3 was built: the yaadgaar gateway's
/// `list_projects` answered `yadgarhq/docs` with this id on 2026-12-23. A merged
/// migration is never edited, so this literal is final.
pub const YADGARHQ_DOCS_PROJECT_ID: &str = "yadgar:project:01a14eab-0b9f-73b8-9f29-2b32d170b01b";

/// The fixed UUIDv5 namespace of tag ids (D35, D86).
///
/// It follows the seeds plan's rule for every module's namespace: UUIDv5 over
/// the URL namespace and `https://github.com/yadgarhq/seeds#tag`. A seed
/// migration has no source file per row, so the name stands in for D42's
/// source path (D86).
pub const TAG_NAMESPACE: &str = "b44b684a-2033-586b-b0e5-62eafc4a04a9";

/// The reserved seed set (ADR-1624) and each tag's id,
/// `yadgar:tag:<uuidv5(TAG_NAMESPACE, name)>`. `ledger-` is a prefix row.
pub const RESERVED: [(&str, &str); 4] = [
    (
        "feedback",
        "yadgar:tag:adec7a3d-c61b-5cf3-8740-a5de7d98fcf0",
    ),
    (
        "decision",
        "yadgar:tag:7c290f69-dc22-5287-bd8f-4d4e063672ef",
    ),
    (
        "agent-prompt",
        "yadgar:tag:614266b6-6136-5228-a2d2-4df975738a3e",
    ),
    ("ledger-", "yadgar:tag:de296bea-af88-543f-9c15-63e57e562837"),
];

/// The seeded id of a reserved name, or `None` for any other name.
pub fn id_of(name: &str) -> Option<&'static str> {
    RESERVED.iter().find(|(n, _)| *n == name).map(|(_, id)| *id)
}
