//! `tag-db` — the only writer of the estate-wide tag vocabulary (D4, D51).
//!
//! It holds no business rules. Its job is the boundary: one call is one
//! transaction (D5), and the logic service `tag` reaches this store only over
//! gRPC — never by opening a connection of its own.
//!
//! This is the skeleton stage (S3 of `plans/the-tag-module.md`): boot, TLS, the
//! schema and the reserved-tag seed. Every `TagDbService` RPC answers
//! `UNIMPLEMENTED` until S4 and S5 land.

#![forbid(unsafe_code)]

pub mod boot;
pub mod rotate;
pub mod schema;
pub mod seed;
pub mod service;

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
