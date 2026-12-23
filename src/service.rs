//! `TagDbService`: the RPC surface and its instrumentation.
//!
//! S4 implements `ResolveTags` (`resolve`) and the three reads `ListTags`,
//! `BatchGetTags` and `ExpandTags` (`read`). The three curation RPCs are
//! served, recorded and answered `UNIMPLEMENTED` until S5
//! (`plans/the-tag-module.md`). What a handler does HERE is read the caller's
//! deadline, start a `Call`, hand off, and record what came back.
//!
//! **A STUB IS RECORDED EVEN THOUGH IT DOES NOTHING.** A call that reaches
//! this module is a call a dashboard must see, and a caller wired before S5
//! lands is exactly the one worth noticing (D67).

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

/// The refusal every curation RPC answers until S5. It names the RPC, so a caller (and
/// `tests/rpcs.rs`) can tell this module's stub from a server that does not
/// serve `TagDbService` at all, which answers `UNIMPLEMENTED` too.
fn not_yet(rpc: &str) -> Status {
    Status::unimplemented(format!(
        "TagDbService.{rpc} is not implemented in this tag-db release (curation lands in S5)"
    ))
}

/// Start the record, answer the stub refusal, and close the record with it.
async fn stub<T: prost::Message + std::fmt::Debug>(
    rpc: &'static str,
    kind: Kind,
    scope: &Option<Scope>,
) -> Result<Response<T>, Status> {
    let call = Call::start(SERVICE, rpc, kind, tel_scope(scope));
    call.run(
        async move { Err::<T, Status>(not_yet(rpc)) },
        |r| envelope(r, 0),
        status_name,
    )
    .await
    .map(Response::new)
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
        stub("PromoteTag", Kind::Write, &request.get_ref().scope).await
    }

    async fn alias_tag(
        &self,
        request: Request<AliasTagRequest>,
    ) -> Result<Response<AliasTagResponse>, Status> {
        stub("AliasTag", Kind::Write, &request.get_ref().scope).await
    }

    async fn retire_tag(
        &self,
        request: Request<RetireTagRequest>,
    ) -> Result<Response<RetireTagResponse>, Status> {
        stub("RetireTag", Kind::Write, &request.get_ref().scope).await
    }
}
