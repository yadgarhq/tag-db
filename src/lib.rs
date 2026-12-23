//! `tag-db` — the only writer of the estate-wide tag vocabulary (D4, D51).
//!
//! It holds no business rules. Its job is the boundary: one call is one
//! transaction (D5), and the logic service `tag` reaches this store only over
//! gRPC — never by opening a connection of its own.
//!
//! S3 of `plans/the-tag-module.md` built boot, TLS, the schema and the
//! reserved-tag seed. S4 serves `ResolveTags`, `BatchGetTags`, `ExpandTags`
//! and `ListTags`. S5 serves the three curation RPCs, `PromoteTag`,
//! `AliasTag` and `RetireTag`.

#![forbid(unsafe_code)]

pub mod boot;
mod read;
pub mod resolve;
pub mod retry;
pub mod rotate;
mod rows;
pub mod schema;
pub mod seed;
pub mod service;
pub mod status;
pub mod txn;
pub mod write;

/// Generated from the vendored contract (D16, D70).
///
/// The module tree MIRRORS the protobuf package path, and has to: generated
/// cross-package references are emitted as `super::super::common::v1::Meta`, so
/// a flattened tree fails to compile with an error that points at generated code
/// rather than at this file.
pub mod pb {
    pub mod yadgar {
        pub mod common {
            pub mod v1 {
                tonic::include_proto!("yadgar.common.v1");
            }
        }
        pub mod tag {
            pub mod v1 {
                tonic::include_proto!("yadgar.tag.v1");
            }
        }
    }
}
