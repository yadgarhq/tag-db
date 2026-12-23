//! `TagDbService` over the wire. S4 implements `ResolveTags`, `BatchGetTags`,
//! `ExpandTags` and `ListTags`; the three curation RPCs answer
//! `UNIMPLEMENTED` until S5 lands.
//!
//! **OVER THE WIRE, AND WITH THE SERVICE'S OWN MESSAGE.** A server that never
//! registered `TagDbService` also answers `UNIMPLEMENTED` for every path, so the
//! status alone would pass against a binary that serves nothing. Each case
//! therefore also asserts the message the stub writes, which names the RPC.
//!
//! No engine is involved: the pool is lazy and points nowhere, so the stubs
//! never touch it and `ListTags` fails to acquire within half a second.

use std::time::Duration;

use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::Channel;
use tonic::{Code, Request};
use tonic_prost::ProstCodec;

use yadgar_tag_db::boot;
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbServiceServer;
use yadgar_tag_db::pb::yadgar::tag::v1::*;
use yadgar_tag_db::service::TagDb;

const LIMIT_VARS: [(&str, &str); 5] = [
    ("LISTEN_MAX_CONCURRENT_STREAMS", "256"),
    ("LISTEN_KEEPALIVE_INTERVAL_SECS", "30"),
    ("LISTEN_KEEPALIVE_TIMEOUT_SECS", "10"),
    ("LISTEN_MAX_HEADER_LIST_BYTES", "16384"),
    ("LISTEN_MAX_CONNECTION_AGE_SECS", "1800"),
];

/// The server `main` builds, cleartext, on an ephemeral loopback port.
async fn serve() -> Channel {
    let limits = boot::limits(|key| {
        LIMIT_VARS
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).to_string())
    })
    .expect("limits");
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .acquire_timeout(Duration::from_millis(500))
        .connect_lazy("mysql://unused:unused@127.0.0.1:1/unused")
        .expect("a lazy pool opens no connection");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let router = boot::server(None, &limits)
        .expect("cleartext server")
        .add_service(TagDbServiceServer::new(TagDb::new(pool)));
    tokio::spawn(async move {
        let _ = router
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await;
    });
    tokio::time::timeout(
        Duration::from_secs(10),
        Channel::from_shared(format!("http://127.0.0.1:{port}"))
            .expect("uri")
            .connect(),
    )
    .await
    .expect("connect in time")
    .expect("connect")
}

async fn call<Req>(channel: &Channel, rpc: &'static str, req: Req) -> tonic::Status
where
    Req: prost::Message + Send + Sync + 'static,
{
    let mut grpc = tonic::client::Grpc::new(channel.clone());
    grpc.ready().await.expect("ready");
    let path = PathAndQuery::from_maybe_shared(format!("/yadgar.tag.v1.TagDbService/{rpc}"))
        .expect("path");
    let codec: ProstCodec<Req, ()> = ProstCodec::default();
    grpc.unary(Request::new(req), path, codec)
        .await
        .expect_err(rpc)
}

fn assert_stub(rpc: &str, status: &tonic::Status) {
    assert_eq!(status.code(), Code::Unimplemented, "{rpc}: {status:?}");
    assert!(
        status.message().contains(&format!("TagDbService.{rpc}")),
        "{rpc}: the message must come from tag-db's own stub, got {:?}",
        status.message()
    );
}

#[tokio::test]
async fn the_three_curation_rpcs_answer_unimplemented() {
    let channel = serve().await;
    let cases = [
        (
            "PromoteTag",
            call(&channel, "PromoteTag", PromoteTagRequest::default()).await,
        ),
        (
            "AliasTag",
            call(&channel, "AliasTag", AliasTagRequest::default()).await,
        ),
        (
            "RetireTag",
            call(&channel, "RetireTag", RetireTagRequest::default()).await,
        ),
    ];
    for (rpc, status) in &cases {
        assert_stub(rpc, status);
    }
}

/// S4's four RPCs are served, not stubbed. Each request below is refused
/// before it reaches the engine, or fails to reach the unreachable one, and
/// neither is `UNIMPLEMENTED`.
#[tokio::test]
async fn the_four_s4_rpcs_are_served() {
    let channel = serve().await;
    let cases = [
        (
            "ResolveTags",
            call(
                &channel,
                "ResolveTags",
                ResolveTagsRequest {
                    tags: vec!["Foo".into()],
                    ..Default::default()
                },
            )
            .await,
        ),
        (
            "BatchGetTags",
            call(&channel, "BatchGetTags", BatchGetTagsRequest::default()).await,
        ),
        (
            "ExpandTags",
            call(&channel, "ExpandTags", ExpandTagsRequest::default()).await,
        ),
        (
            "ListTags",
            call(&channel, "ListTags", ListTagsRequest::default()).await,
        ),
    ];
    for (rpc, status) in &cases {
        assert_ne!(status.code(), Code::Unimplemented, "{rpc}: {status:?}");
    }
    for (rpc, status) in &cases[..3] {
        assert_eq!(status.code(), Code::InvalidArgument, "{rpc}: {status:?}");
    }
}
