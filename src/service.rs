//! `TagDbService`: the RPC surface and its instrumentation.
//!
//! `ResolveTags` (`resolve`), the three reads `ListTags`, `BatchGetTags` and
//! `ExpandTags` (`read`, S4), and the three curation RPCs `PromoteTag`,
//! `AliasTag` and `RetireTag` (`write`, S5; `plans/the-tag-module.md`). What a
//! handler does HERE is read the caller's deadline, start a `Call`, hand off,
//! and record what came back (D67).

use sqlx::MySqlPool;
use tonic::{Request, Response, Status};
use yadgar_dial::Deadline;
use yadgar_telemetry::estimator::Class;
use yadgar_telemetry::grpc::status_name;
use yadgar_telemetry::observe::{Call, Outcome};
use yadgar_telemetry::pb::yadgar::telemetry::v1::Kind;

use crate::pb::yadgar::common::v1::Scope;
use crate::pb::yadgar::tag::v1::tag_db_service_server::TagDbService;
use crate::pb::yadgar::tag::v1::*;

/// This service's name, on every telemetry record and on the rotation watcher's
/// gauges. ONE spelling, because a dashboard selects on it.
pub const SERVICE: &str = "tag-db";

pub struct TagDb {
    pub(crate) pool: MySqlPool,
}

impl TagDb {
    pub fn new(pool: MySqlPool) -> Self {
        Self { pool }
    }

    /// The pool every RPC runs its one transaction on (D5).
    pub fn pool(&self) -> &MySqlPool {
        &self.pool
    }
}

/// Copy the scope fields a record needs, before the request is consumed.
///
/// Empty strings when the scope is absent: telemetry must never be the thing
/// that fails a request (D67).
fn tel_scope(scope: &Option<Scope>) -> yadgar_telemetry::observe::Scope {
    let field = |f: fn(&Scope) -> &String| scope.as_ref().map(f).cloned().unwrap_or_default();
    yadgar_telemetry::observe::Scope {
        request_id: field(|s| &s.request_id),
        instance_id: field(|s| &s.instance_id),
        user_id: field(|s| &s.user_id),
        project_id: field(|s| &s.project_id),
    }
}

/// What every handler records. `rows` is the one field that differs: the row
/// count for a list is the LIST, not one.
fn envelope<T: prost::Message + std::fmt::Debug>(response: &T, rows: u32) -> Outcome {
    Outcome {
        status: "OK",
        payload: format!("{response:?}"),
        encoded_bytes: Some(prost::Message::encoded_len(response) as u64),
        class: Class::Envelope,
        rows,
        ..Default::default()
    }
}

#[tonic::async_trait]
impl TagDbService for TagDb {
    async fn resolve_tags(
        &self,
        request: Request<ResolveTagsRequest>,
    ) -> Result<Response<ResolveTagsResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "ResolveTags", Kind::Write, tel_scope(&req.scope));
        call.run(
            async move { self.resolve(req, deadline).await },
            |r| envelope(r, r.tags.len() as u32),
            status_name,
        )
        .await
        .map(Response::new)
    }

    async fn batch_get_tags(
        &self,
        request: Request<BatchGetTagsRequest>,
    ) -> Result<Response<BatchGetTagsResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "BatchGetTags", Kind::Read, tel_scope(&req.scope));
        call.run(
            async move { self.batch_get(req, deadline).await },
            |r| envelope(r, r.tags.len() as u32),
            status_name,
        )
        .await
        .map(Response::new)
    }

    async fn expand_tags(
        &self,
        request: Request<ExpandTagsRequest>,
    ) -> Result<Response<ExpandTagsResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "ExpandTags", Kind::Read, tel_scope(&req.scope));
        call.run(
            async move { self.expand(req, deadline).await },
            |r| envelope(r, r.expansions.len() as u32),
            status_name,
        )
        .await
        .map(Response::new)
    }

    async fn list_tags(
        &self,
        request: Request<ListTagsRequest>,
    ) -> Result<Response<ListTagsResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "ListTags", Kind::Read, tel_scope(&req.scope));
        call.run(
            async move { self.list(req, deadline).await },
            |r| envelope(r, r.tags.len() as u32),
            status_name,
        )
        .await
        .map(Response::new)
    }

    async fn promote_tag(
        &self,
        request: Request<PromoteTagRequest>,
    ) -> Result<Response<PromoteTagResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "PromoteTag", Kind::Write, tel_scope(&req.scope));
        call.run(
            async move { self.promote(req, deadline).await },
            |r| envelope(r, 1),
            status_name,
        )
        .await
        .map(Response::new)
    }

    async fn alias_tag(
        &self,
        request: Request<AliasTagRequest>,
    ) -> Result<Response<AliasTagResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "AliasTag", Kind::Write, tel_scope(&req.scope));
        call.run(
            async move { self.alias(req, deadline).await },
            |r| envelope(r, 1),
            status_name,
        )
        .await
        .map(Response::new)
    }

    async fn retire_tag(
        &self,
        request: Request<RetireTagRequest>,
    ) -> Result<Response<RetireTagResponse>, Status> {
        let deadline = Deadline::of(&request);
        let req = request.into_inner();
        let call = Call::start(SERVICE, "RetireTag", Kind::Write, tel_scope(&req.scope));
        call.run(
            async move { self.retire(req, deadline).await },
            |r| envelope(r, 1),
            status_name,
        )
        .await
        .map(Response::new)
    }
}
