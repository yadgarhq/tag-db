//! Boot order is the decision here, not the wiring.
//!
//! Probe, migrate, then serve — and the service does not report ready until all
//! three have succeeded. D7 makes a capability gap a boot failure, and D69 puts
//! the probe before the pool is declared ready precisely so a failure is a
//! crash-loop rather than a pod that accepts traffic and fails queries. Under
//! D68 the second shape is actively harmful: a pod that starts and then errors is
//! one the HPA adds replicas around.

use std::net::SocketAddr;
use std::path::PathBuf;

use sqlx::{Connection, MySqlPool};
use tonic::transport::Server;
use yadgar_lifecycle::{drain_within, Drain, DRAIN_BUDGET};
use yadgar_store::capability::{Capability, CapabilitySet};
use yadgar_store::credentials::{CredentialSource, Secret};
use yadgar_store::migrate::LockOptions;
use yadgar_store::pool::PoolConfig;
use yadgar_store::{migrate, probe};

use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbServiceServer;
use yadgar_tag_db::{boot, rotate, schema, service::TagDb};

/// What this module needs of its engine (D69). Addressed, not ranked — so no
/// vector search and no full-text (D10). Requiring either would make this module
/// refuse to boot on an engine that serves it perfectly well.
fn required() -> CapabilitySet {
    CapabilitySet::from([Capability::Transactions, Capability::RowLocking])
}

/// A knob this process reads from ONE source, refusing rather than inventing.
///
/// It replaces `env_or(key, default)`, and deleting the `default` parameter is
/// more of the point than the rename: while the helper took one, every knob in
/// this binary had somewhere for a fallback to live, and a fallback is invisible
/// at the point of use, survives an upgrade unnoticed, and makes the effective
/// setting depend on which layer a reader happens to inspect (ADR-0569).
///
/// AN EMPTY VALUE REFUSES TOO, AND WITH ITS OWN MESSAGE. A set-but-empty
/// variable and an absent one collapsing into a single branch is a defect this
/// estate found three separate times in one week: Helm renders an unset value as
/// `""`, so the empty case is what a nulled chart value actually produces, and it
/// is the one an operator is most likely to hit.
///
/// The same helper in the shape `boot::pool_config` needs — a lookup passed in
/// rather than `std::env` read directly — is `boot::env_required`. Two functions
/// rather than one because nothing in a binary entry point is reachable from a
/// test, so the knobs that must be testable are read through the lookup.
fn env_required(key: &str) -> Result<String, String> {
    match std::env::var(key) {
        Ok(value) if !value.is_empty() => Ok(value),
        Ok(_) => Err(format!(
            "{key} is set but EMPTY. It has no compiled-in default (ADR-0569), so there is \
             nothing to fall back to. The chart renders it; a values override that nulls it \
             produces exactly this."
        )),
        Err(_) => Err(format!(
            "{key} is NOT SET. It has no compiled-in default (ADR-0569): this process reads \
             it from the environment alone and refuses to start rather than invent a value. \
             The chart renders it."
        )),
    }
}

/// `value.parse::<SocketAddr>()`, naming `key` in the refusal — a bare
/// `.parse()?` converts via `Box<dyn Error>`'s blanket `From<AddrParseError>`
/// and prints only "invalid socket address syntax" for both `LISTEN` and
/// `METRICS_LISTEN` alike (ledgers 1257, 748; card C-DB1).
fn parse_listen_addr(key: &str, value: &str) -> Result<SocketAddr, String> {
    value.parse().map_err(|source: std::net::AddrParseError| {
        format!("{key} is {value:?}, which is not a usable address: {source}")
    })
}

/// The process entry point: run the service, and print a refusal as its SENTENCE.
///
/// **NOT `main() -> Result`.** Rust prints a `main` that returns `Err` with
/// DEBUG, so a `BootError` arrived as its variant name (`ObsoleteRequireTls`)
/// and even a refusal already converted to its sentence arrived as a quoted,
/// escaped string — `Error: "… is \"0\" …"`. ADR-0569 asks a refusal to name the
/// knob and where it is set; an operator reading a crash loop must get that as
/// plain text. `tests/boot_message.rs` runs the binary and holds it.
///
/// The exit status is unchanged: an `Err` from `main` exits 1, and so does
/// `ExitCode::FAILURE`.
#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    // EVERY REFUSAL THIS PROCESS CAN REACH BEFORE IT TOUCHES THE ENGINE, in one
    // call. Destructured rather than carried as a value, so each name below
    // reads exactly as it did when these lines stood here.
    let Configured {
        config,
        migration_lock,
        tls,
        mut server,
        secret,
        tls_inputs,
        schedule,
    } = configure()?;

    // 1. PROBE and 2. MIGRATE, in that order and neither optional. The whole of
    //    D7 and of the migration refusal is in `probe_and_migrate`.
    let pool = probe_and_migrate(&config, &secret, &migration_lock).await?;

    // 3. SERVE. Only now.
    install_metrics()?;

    // AFTER THE EXPORTER, NEVER BEFORE IT: a value recorded while there is no
    // recorder is a value nobody ever sees. This is the half of the rotation work
    // that makes a failure LOUD — if the watcher below dies, this gauge still
    // shows the loaded leaf ageing out.
    tls_inputs.export_not_after();

    let addr: SocketAddr = parse_listen_addr("LISTEN", &env_required("LISTEN")?)?;

    // ARMED BEFORE THE SERVER IS SPAWNED, and that ordering is the fix rather
    // than an accident of where the line sits. `boot::shutdown` is a `fn`
    // returning a future rather than an `async fn`, so both signal handlers
    // install when it is CALLED — a SIGTERM arriving between here and the first
    // poll of the future would otherwise take the process's default disposition
    // and kill it outright, mid-transaction.
    //
    // The behaviour is `yadgar_lifecycle::shutdown`'s; `boot::shutdown` is the
    // three lines that turn its `io::Error` into a `BootError`, so this line
    // reads and fails exactly as it did.
    //
    // Stringified like every other refusal in this function, for the reason
    // given above.
    let signals = boot::shutdown().map_err(|e| e.to_string())?;
    let incoming = boot::bind(addr).await?; // bound BEFORE the line below: boot::bind

    // `watching` is recorded for the reason `tls` is: a zero there is a process
    // that will notice nothing, and it must be answerable from the boot log
    // rather than inferred from which variables somebody believes they set.
    tracing::info!(
        %addr,
        tls = tls.is_some(),
        client_auth = %tls.as_ref().map_or(boot::ClientAuth::Off, |t| t.client_auth()),
        watching = tls_inputs.watched().len(),
        rotation_poll_secs = schedule.poll().as_secs(),
        rotation_splay_max_secs = schedule.splay_max().as_secs(),
        drain_budget_secs = DRAIN_BUDGET.as_secs(),
        "tag-db listening"
    );

    // THE SERVER IS SPAWNED WITH A ONESHOT AS ITS SHUTDOWN FUTURE, and the wait
    // happens OUTSIDE it. `drain_within` starts the budget's clock when shutdown
    // is REQUESTED; a `timeout` wrapped round the serving future itself would fix
    // its deadline at boot and end the process a few seconds later on every boot,
    // having asked nothing to stop.
    let (ask_to_stop, stop_requested) = tokio::sync::oneshot::channel();
    let serve = server
        .add_service(TagDbServiceServer::new(TagDb::new(pool)))
        // ONE DRAIN PATH, TWO REASONS TO TAKE IT. `serve_with_incoming_shutdown`
        // stops accepting and lets in-flight calls finish, so the rotation exit
        // gets the same drain a signal does rather than a second mechanism beside
        // it.
        .serve_with_incoming_shutdown(incoming, async {
            let _ = stop_requested.await;
        });
    let serving = tokio::spawn(serve);

    // WHAT ENDS THE SERVE, and nothing else does — see `stop_when`. Built here
    // and polled by `drain_within` below, exactly as the inline `async` block it
    // replaces was: an `async fn` runs nothing until something polls it.
    let stop = stop_when(signals, tls_inputs, schedule);

    match drain_within(serving, ask_to_stop, stop, DRAIN_BUDGET).await {
        Drain::Finished(result) => result.map_err(|e| boot::serve_refusal(addr, &e))?,
        // EXIT 0 ANYWAY. The restart is the point; a drain that overran is worth
        // an error in the log, not a CrashLoopBackOff on top of it.
        Drain::Overran => tracing::error!(
            budget_secs = DRAIN_BUDGET.as_secs(),
            "the drain did not finish within its budget; ending anyway with calls still in \
             flight. A request blocked this long is the thing to look at"
        ),
    }

    Ok(())
}

/// The BINARY installs the exporter, never the library — a library that
/// installs one picks the backend for every service linking it. A failure here
/// is logged and ignored: a service that cannot export metrics should still
/// serve traffic, which is D67's rule applied to the metrics path too.
///
/// Its own function since `run` stopped being `#[tokio::main]`: clippy's
/// cognitive-complexity ceiling did not see through the macro, and does now.
fn install_metrics() -> Result<(), Box<dyn std::error::Error>> {
    let metrics_addr: SocketAddr =
        parse_listen_addr("METRICS_LISTEN", &env_required("METRICS_LISTEN")?)?;
    if let Err(e) = yadgar_telemetry::metrics::install_prometheus(metrics_addr) {
        tracing::warn!(error = %e, "metrics endpoint unavailable; continuing without it");
    }
    Ok(())
}

/// What ends the serve, and nothing else does.
///
/// **THE BUDGET IS PART OF THIS RATHER THAN A FOLLOW-UP TO IT.** tokio never
/// unregisters a libc signal handler, so once the rotation arm wins this
/// `select!` a later SIGTERM is SWALLOWED and only SIGKILL remains. A watcher
/// added without `drain_within` would trade an expired certificate for a pod
/// that cannot be stopped politely — which is why the caller hands the future
/// this returns to `drain_within` and never awaits it directly.
async fn stop_when(
    signals: impl std::future::Future<Output = ()>,
    tls_inputs: rotate::Inputs,
    schedule: rotate::Schedule,
) {
    tokio::select! {
        // SIGTERM and SIGINT, already armed by the caller. SIGTERM is the one
        // Kubernetes sends.
        () = signals => {}
        // `rotate::watch` resolves ONLY when it has read a change, and never
        // at all when there is nothing to watch.
        () = rotate::watch(tls_inputs, schedule) => {}
    }
}

/// The subscriber every line of this boot sequence is written to.
///
/// FIRST, and before `configure` — `boot::listener` warns when a certificate is
/// configured beside a flag that is not "1", and a warning emitted before the
/// subscriber exists is one nobody ever reads.
fn init_tracing() {
    tracing_subscriber::fmt()
        .json()
        // A DEFAULT, because from_default_env() with RUST_LOG unset enables
        // NOTHING — the service runs silently and its boot sequence, its
        // capability probe result and its errors all vanish. Found by deploying:
        // two replicas were Running and `kubectl logs` returned nothing at all,
        // so the only way to see why one had restarted was the previous
        // container's exit output.
        //
        // A service nobody can observe is one D67 cannot measure either.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("info") // ADR-0569-EXCEPTION(LIB): the log level is observability, not behaviour.
            }),
        )
        .init();
}

/// Everything this process reads and CHECKS before it opens a socket or reaches
/// the engine.
///
/// **A `Server` IS IN HERE, and that is ordering rather than tidiness.**
/// `boot::server` is the step that decodes the PEM and matches the certificate
/// against its key, so a deployment that asked for TLS and got the mount wrong
/// must exit on it BEFORE the credential is read and long before the probe.
/// D69 puts the refusals first; carrying the built server out of this function
/// is how that order survives the extraction.
///
/// **`LISTEN` AND `METRICS_LISTEN` ARE NOT HERE.** Both are read after the
/// migration in `main`, exactly where they were, because moving them forward
/// would change which refusal an operator sees first for a broken environment.
struct Configured {
    config: PoolConfig,
    migration_lock: LockOptions,
    tls: Option<boot::ServerTls>,
    server: Server,
    secret: Secret,
    tls_inputs: rotate::Inputs,
    schedule: rotate::Schedule,
}

/// Read the environment and the mounted files, refusing rather than guessing.
///
/// The order of the reads is the contract: an operator must meet the same first
/// refusal for the same broken input, so nothing here is reordered or made lazy.
fn configure() -> Result<Configured, Box<dyn std::error::Error>> {
    // Every default, every refusal and both transport modes live in `boot`,
    // which a test can reach. These lines are the whole of the configuration
    // decision.
    //
    // `.to_string()` on the way out, and not decoration: `main` returns
    // `Box<dyn Error>`, which Rust prints with DEBUG — so a bare `?` put
    // `ObsoleteRequireTls` on the operator's terminal instead of the paragraph
    // saying which key to set instead. Every refusal in `boot` is written as a
    // sentence for somebody reading a crash loop, and Debug threw all of them
    // away. `yadgarhq/task` has stringified for the same reason since its own transport
    // landed.
    let config = boot::pool_config(|key| std::env::var(key).ok()).map_err(|e| e.to_string())?;
    // The migration lock's wait, read beside the pool's knobs (ledger 814,
    // ADR-0837). `store` has no default for it any more.
    let migration_lock =
        boot::migration_lock(|key| std::env::var(key).ok()).map_err(|e| e.to_string())?;

    // THE LISTENER'S transport, read and CHECKED before anything else — the PEM
    // decoded, the certificate matched against its key. A deployment that asked
    // for TLS and got the mount wrong exits here, without opening a socket and
    // without touching the engine. D69 puts the refusals first, and this one is
    // cheaper than the probe.
    //
    // `boot::server` is the only server construction in this binary, which is
    // structural rather than tidy: the downgrade this guards against is a
    // listener that opens in cleartext because TLS configuration failed, and
    // with one construction site there is nowhere else to write it.
    let tls = boot::listener(|key| std::env::var(key).ok()).map_err(|e| boot::refusal(&e))?;
    let limits =
        boot::limits(|key| std::env::var(key).ok()).map_err(|e| boot::limits_refusal(&e))?;
    let server = boot::server(tls.as_ref(), &limits).map_err(|e| boot::refusal(&e))?;

    // The credential never arrives as an environment variable — it is a mounted
    // Secret the operator issued (D58), read through the seam so this module has
    // no idea which deployment target it is on.
    // THE PATH IS HOISTED INTO A VARIABLE because two things need it: the read
    // below, and the rotation watch set. `Secret` deliberately holds the VALUE
    // and not where it came from, so the path has to be named once here rather
    // than recovered from the secret afterwards.
    //
    // NO COMPILED-IN PATH BEHIND IT ANY MORE (ADR-0569). The chart renders
    // DB_PASSWORD_FILE beside the `db-password` mount that puts the file there,
    // so the path is stated once where a reader meets the mount rather than
    // twice, in two repositories, with only luck keeping them equal.
    let db_password_file: PathBuf = env_required("DB_PASSWORD_FILE")?.into();
    let secret: Secret = CredentialSource::SecretFile(db_password_file.clone()).resolve()?;

    // STEP 2A OF THE ROTATION-KNOB CUT-OVER (ADR-0569, ADR-0570). The document
    // `yadgarhq/config` renders into the `shared` ConfigMap, mounted at
    // `/etc/yadgar/config/shared/shared.yaml`. There is no compiled-in default
    // behind it any more: an absent, empty, or half-written document refuses the
    // boot and names the file. The chart still sets TLS_ROTATION_POLL_SECS and
    // TLS_ROTATION_SPLAY_MAX_SECS — this binary no longer reads either, but they
    // stay so a rollout that lands this chart before this binary's digest still
    // resolves a schedule on the old one. The runbook is `yadgarhq/deploy`'s
    // MIGRATION_NOTES.md, steps 2a and 2b — NOT this repository's, which has no
    // such section.
    let rotation_config = rotate::Configuration::mounted();

    // THE WATCH SET, ASSEMBLED FROM THE RESOLVED CONFIGURATION AND HASHED AS THE
    // PROCESS READS IT (ADR-0523). It is built HERE, immediately after the last
    // of its members is read, rather than at the point the watcher is spawned:
    // deferring the first reading to the watcher's first poll would put the whole
    // of probe-migrate-serve inside a window where a kubelet swap quietly becomes
    // the baseline, and the real rotation would never be noticed.
    //
    // FOUR MATERIALS, THREE OF WHICH ARE NOT THE CERTIFICATE. ADR-0523's rule is
    // about provenance rather than payload — the database password is read once
    // and baked into a pool that outlives every reconnect, the engine's CA is
    // mounted the same way, and the mounted configuration document (step 2a)
    // joins the same set as a fourth `Material` — so all three are watched
    // exactly as the leaf is.
    //
    // ONE CALL, AND THE SAME ONE `tests/assembly.rs` MAKES. Nothing in a binary
    // entry point is reachable from a test, so a member deleted from a list built
    // HERE would compile, pass everything, and ship a process blind to that file.
    // The list lives in `rotate::watch_set`.
    let tls_inputs = rotate::watch_set(
        tls.as_ref(),
        &db_password_file,
        config.ssl_ca.as_deref(),
        &rotation_config,
    );

    // How often those files are re-hashed, and how long THIS pod waits before
    // acting on a change. The splay is what stops both replicas exiting inside
    // the same kubelet sync window — a PDB constrains eviction and does not
    // govern a self-exit.
    //
    // READ FROM THE SAME DOCUMENT THE WATCH SET JUST JOINED (step 2a). A value
    // the document names and this binary cannot use is a mistake to refuse, not
    // one to paper over with a default nobody chose — and refusing it here means
    // it is refused on a cleartext deployment too, which is where it would
    // otherwise sit unnoticed until the cut-over.
    //
    // PARSED AT BOOT rather than at the first poll, so a mistyped interval fails
    // the boot instead of becoming a hot loop nobody would see.
    let schedule = rotation_config.schedule().map_err(|e| e.to_string())?;

    Ok(Configured {
        config,
        migration_lock,
        tls,
        server,
        secret,
        tls_inputs,
        schedule,
    })
}

/// Steps 1 and 2 of the boot order, and the pool that survives them.
///
/// They are one function because they are one decision: the probe runs on a
/// connection of its own and BEFORE the pool exists, and nothing may reach the
/// engine between them.
async fn probe_and_migrate(
    config: &PoolConfig,
    secret: &Secret,
    migration_lock: &LockOptions,
) -> Result<MySqlPool, Box<dyn std::error::Error>> {
    // 1. PROBE, on a connection of its own and before the pool exists. Refusing
    //    here is the whole point of D7.
    //
    //    Its own CONNECTION, never its own connection OPTIONS. This used to be a
    //    `format!`-ed DSN with no `ssl-mode` in it, so the probe ran on sqlx's
    //    `Preferred` default — which falls back to an unencrypted connection —
    //    while the pool three lines down was on `Required`. The options come
    //    from the same function the pool uses, so the two cannot disagree.
    //
    //    `.to_string()` for the same reason `pool_config` above carries it:
    //    building these options REFUSES `verify_ca`, and that refusal is a
    //    paragraph naming the mode to use instead. A bare `?` would Debug-print
    //    `SslModeCannotVerify { .. }` into the crash loop and throw the sentence
    //    away.
    let options = boot::probe_connect_options(config, secret).map_err(|e| e.to_string())?;
    let mut conn = sqlx::MySqlConnection::connect_with(&options).await?;
    let report = probe::run(&mut conn).await?;
    report.satisfies(&required())?;
    conn.close().await?;
    tracing::info!("engine satisfies the required capabilities");

    // 2. MIGRATE. Refuses outright if the database is ahead of this binary.
    let pool = yadgar_store::pool::connect(config, secret).await?;
    let applied = migrate::apply(&pool, &schema::migrations()?, migration_lock).await?;
    tracing::info!(applied, "schema at migration {applied}");

    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::{env_required, parse_listen_addr};

    /// MUTATION: reverting to a bare `.parse()?` turns this red — the
    /// message becomes the standard library's "invalid socket address
    /// syntax", naming neither `LISTEN` nor the value.
    #[test]
    fn an_unusable_address_names_the_key_and_the_value() {
        let err = parse_listen_addr("LISTEN", "notanaddr").unwrap_err();
        assert!(err.contains("LISTEN"), "must name the variable: {err}");
        assert!(err.contains("notanaddr"), "must show the value: {err}");
    }

    #[test]
    fn a_usable_address_is_returned_verbatim() {
        let addr = parse_listen_addr("LISTEN", "0.0.0.0:50051").unwrap();
        assert_eq!(addr.to_string(), "0.0.0.0:50051");
    }

    // Each test owns a UNIQUE key. `std::env` is process-global and `cargo test`
    // runs these on threads of one process, so tests sharing a variable name
    // would pass or fail depending on scheduling.

    /// The case a naive test omits, and the only one that proves the value is
    /// USED. A test that merely asserts "boot succeeds" passes just as happily
    /// with a compiled-in default still in place behind the read.
    #[test]
    fn a_set_value_is_returned_verbatim() {
        std::env::set_var("YADGAR_TEST_TAG_DB_PRESENT", "0.0.0.0:50051");
        assert_eq!(
            env_required("YADGAR_TEST_TAG_DB_PRESENT").as_deref(),
            Ok("0.0.0.0:50051")
        );
    }

    #[test]
    fn an_absent_knob_refuses_and_names_itself() {
        std::env::remove_var("YADGAR_TEST_TAG_DB_ABSENT");
        let err = env_required("YADGAR_TEST_TAG_DB_ABSENT").unwrap_err();
        assert!(
            err.contains("YADGAR_TEST_TAG_DB_ABSENT"),
            "the refusal must name the knob, got: {err}"
        );
        assert!(err.contains("NOT SET"), "got: {err}");
    }

    /// **THE CASE THAT DISCRIMINATES.** Helm renders an unset value as `""`, so
    /// a nulled chart value arrives here as set-but-empty rather than as absent.
    /// An implementation that collapses the two into one branch is the defect
    /// this estate found three separate times in one week, so the messages are
    /// asserted to DIFFER rather than merely to exist.
    #[test]
    fn an_empty_knob_refuses_with_its_own_message() {
        std::env::set_var("YADGAR_TEST_TAG_DB_EMPTY", "");
        std::env::remove_var("YADGAR_TEST_TAG_DB_EMPTY_ABSENT");
        let empty = env_required("YADGAR_TEST_TAG_DB_EMPTY").unwrap_err();
        let absent = env_required("YADGAR_TEST_TAG_DB_EMPTY_ABSENT").unwrap_err();
        assert!(empty.contains("set but EMPTY"), "got: {empty}");
        assert!(
            empty.replace("YADGAR_TEST_TAG_DB_EMPTY", "K")
                != absent.replace("YADGAR_TEST_TAG_DB_EMPTY_ABSENT", "K"),
            "empty and absent must not share one message"
        );
    }
}
