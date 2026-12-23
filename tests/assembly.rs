//! WHICH FILES THIS DEPLOYMENT WATCHES — the half of ADR-0523's rotation
//! watcher that is this repository's own.
//!
//! The watcher's BEHAVIOUR is `yadgar-lifecycle`'s and is tested there, against
//! the atomic `..data` swap kubelet really performs: that a change ends the
//! watch, that an identical-bytes swap does not, that an unreadable mount is
//! survived, that the leaf rather than the issuer is what the gauge reports.
//! None of that is repeated here. What is here is the claim only this repository
//! can make: **an `tag-db` configured this way reads exactly these files, so
//! exactly these files are watched.**
//!
//! **THE MUTANT THIS FILE EXISTS TO KILL.** The watch set is one call in
//! `main.rs`, and no test in this repository spawns the binary — so a member
//! deleted from the list would compile, pass the whole suite, and ship a process
//! that would never notice that file rotating. Every case below goes through
//! [`yadgar_tag_db::rotate::watch_set`], the SAME function `main.rs` calls.
//!
//! **THREE OF THE FOUR MATERIALS ARE NOT TRANSPORT.** The database password is
//! not a certificate and the engine's CA is not one this process presents; both
//! are read once at boot out of mounts that rotate, and ADR-0523's rule is about
//! provenance rather than payload. The mounted configuration document (step 2a,
//! ADR-0569, ADR-0570) is the fourth, and it is unconditional rather than
//! `Option`-shaped like the CA — every deployment mounts it. A watch set
//! admitting only TLS files would be EMPTY in the cleartext deployment this
//! estate runs today; it no longer can be, now that the password and the
//! mounted document are both unconditional members.
//!
//! CERTIFICATES ARE MINTED PER RUN, for the reason `tests/serve_tls.rs` gives: a
//! fixture key in the repository is a secret in the repository, and it expires
//! on a date nobody is watching.
//!
//! **NO METRICS RECORDER HERE, DELIBERATELY.** The gauge NAMES belong to
//! `yadgar-lifecycle` and are asserted there. What this file needs of the leaf
//! is that the RIGHT certificate was parsed, and `Inputs::not_after` answers
//! that without a recorder — so the metric is proved by the value it would
//! carry rather than by a second dev-dependency.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, OnceLock};

use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, CertifiedIssuer, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};

use yadgar_tag_db::boot::{self, ServerTls};
use yadgar_tag_db::rotate::{self, Configuration, Presented};

/// The leaf's expiry, and the issuing authority's — DELIBERATELY DIFFERENT and
/// deliberately a decade apart. cert-manager writes the leaf first and the chain
/// after it, so an implementation that parsed the LAST certificate in the file
/// would report an expiry ten years out.
const LEAF_NOT_AFTER: i64 = 1_813_017_600; // 2027-06-15T00:00:00Z

/// One reading of the clock per PROCESS, so two runs that the OS gave the same
/// recycled pid do not name the same directories. It varies per run and never
/// within one, which is what leaves [`dir_name`] with exactly one varying part
/// (see `tests/serve_tls.rs`'s `run_id`, ledger 629).
fn run_id() -> u128 {
    static RUN: OnceLock<u128> = OnceLock::new();
    *RUN.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    })
}

/// The name of one temporary directory, unique within this process by
/// CONSTRUCTION.
///
/// **THE CLOCK IS NOT A UNIQUENESS SOURCE ACROSS THREADS.** The name used to be
/// `prefix` plus `pid` plus a fresh nanosecond reading. Every test in this
/// binary shares the pid and they run on threads, so two concurrent calls
/// collided whenever both readings landed on the same nanosecond — measured on
/// this tree at 1525 of 32000 collisions across 16 threads (ledger 710). The
/// counter is the ONLY part that varies within a run, which is what makes the
/// property assertable rather than merely likely.
fn dir_name(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}-{}",
        std::process::id(),
        run_id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// THE CONCURRENT PROPERTY, which is the one that reproduces ledger 710's
/// defect. Every test in this binary shares a pid, and a clock read is not a
/// nonce across threads: two concurrent calls can read the same nanosecond and
/// both proceed against the same directory name.
#[test]
fn concurrent_names_are_all_distinct() {
    const THREADS: usize = 16;
    const PER_THREAD: usize = 2000;

    let start = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                (0..PER_THREAD)
                    .map(|_| dir_name("yadgar-tag-db-assembly"))
                    .collect::<Vec<_>>()
            })
        })
        .collect();

    let all: Vec<String> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let distinct: HashSet<&String> = all.iter().collect();
    assert_eq!(
        distinct.len(),
        THREADS * PER_THREAD,
        "{} of {} names collided across {THREADS} threads",
        THREADS * PER_THREAD - distinct.len(),
        THREADS * PER_THREAD
    );
}

/// A directory that deletes itself, standing in for the mount.
struct Mount(PathBuf);

impl Mount {
    fn new(files: &[(&str, String)]) -> Self {
        let path = std::env::temp_dir().join(dir_name("yadgar-tag-db-assembly"));
        std::fs::create_dir_all(&path).unwrap();
        for (name, contents) in files {
            std::fs::write(path.join(name), contents).unwrap();
        }
        Self(path)
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Everything a fully configured `tag-db` reads at boot.
///
/// `tls.pem` holds the leaf FOLLOWED BY the authority that issued it, which is
/// the shape cert-manager writes.
fn mount() -> Mount {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.not_after = date_time_ymd(2037, 6, 15);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "yadgar-tag-db assembly test authority");
    let ca = CertifiedIssuer::self_signed(ca_params, ca_key).unwrap();

    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["tag-db".to_string()]).unwrap();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_after = date_time_ymd(2027, 6, 15);
    params.distinguished_name.push(DnType::CommonName, "tag-db");
    let leaf = params.signed_by(&key, &ca).unwrap();

    Mount::new(&[
        ("tls.pem", format!("{}{}", leaf.pem(), ca.pem())),
        ("tls-key.pem", key.serialize_pem()),
        ("db-ca.pem", ca.pem()),
        // The authority a verifying listener checks CALLERS against (B-U5).
        ("client-ca.pem", ca.pem()),
        // NOT A CERTIFICATE, and in the set for exactly the reason ADR-0523
        // gives: the process read it at boot, the chart mounts it as a DIRECTORY
        // so it can rotate, and it is baked into a pool that outlives every
        // reconnect. A TRAILING NEWLINE, because `kubectl create secret
        // --from-file` keeps the one an editor added.
        ("password", "sentinel-database-password\n".to_string()),
    ])
}

/// The mounted document `yadgarhq/config` renders into the `shared` ConfigMap
/// (step 2a) — under its OWN root, never [`mount`]'s, because the two
/// ConfigMaps land in separate directories in the real deployment and nothing
/// here should suggest otherwise.
fn configuration() -> Configuration {
    let root = std::env::temp_dir().join(dir_name("yadgar-tag-db-assembly-config"));
    std::fs::create_dir_all(root.join("shared")).unwrap();
    std::fs::write(
        root.join("shared").join("shared.yaml"),
        "tlsRotation:\n  pollSeconds: 17\n  splayMaxSeconds: 941\n",
    )
    .unwrap();
    Configuration::under(root)
}

/// The listener's transport built the way a DEPLOYMENT builds it — out of the
/// environment, through [`boot::listener`] — rather than by assembling the
/// struct. A test that bypassed the lookup would leave the reading of those
/// names unproven. Client auth `off`: no client CA is read, so none is watched.
fn listener(mount: &Mount) -> ServerTls {
    listener_with(mount, "off")
}

/// The same with a client-auth MODE. A verifying mode names `client-ca.pem`
/// in the mount as LISTEN_TLS_CLIENT_CA_FILE; `off` names it too, which is the
/// shape `off` beside a configured CA takes, and lifecycle drops it.
fn listener_with(mount: &Mount, mode: &str) -> ServerTls {
    let vars = [
        ("LISTEN_TLS_ENABLED", "1".to_string()),
        (
            "LISTEN_TLS_CERT_FILE",
            mount.at("tls.pem").display().to_string(),
        ),
        (
            "LISTEN_TLS_KEY_FILE",
            mount.at("tls-key.pem").display().to_string(),
        ),
        ("LISTEN_TLS_CLIENT_AUTH", mode.to_string()),
        (
            "LISTEN_TLS_CLIENT_CA_FILE",
            mount.at("client-ca.pem").display().to_string(),
        ),
    ];
    boot::listener(|key| {
        vars.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    })
    .expect("the listener's transport")
    .expect("TLS is enabled in this fixture")
}

fn watched(inputs: &rotate::Inputs) -> Vec<String> {
    let mut names: Vec<String> = inputs
        .watched()
        .into_iter()
        .map(|p| {
            Path::new(p)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn a_fully_configured_tag_db_watches_every_file_it_read() {
    let mount = mount();
    let listener = listener(&mount);
    let config = configuration();

    let inputs = rotate::watch_set(
        Some(&listener),
        &mount.at("password"),
        Some(&mount.at("db-ca.pem")),
        &config,
    );

    assert_eq!(
        watched(&inputs),
        vec![
            "db-ca.pem",
            "password",
            "shared.yaml",
            "tls-key.pem",
            "tls.pem"
        ],
        "five files were read at boot, so five files are watched — the fourth transport-or-not \
         member being the mounted configuration document (step 2a)"
    );
    assert_eq!(
        inputs.watched().last().copied(),
        Some(config.path()),
        "the mounted configuration document is folded LAST into `Inputs::of`, and is read from \
         the exact path `Configuration` names — `watched` above compares BASENAMES, so on its \
         own it would not catch a fold-order regression, nor a `Configuration` pointed at the \
         wrong root: `shared.yaml` matches whatever directory it came from"
    );
    assert!(
        inputs.unread_at_boot().is_empty(),
        "every member of the set was readable when it was hashed"
    );
}

#[test]
fn the_private_key_is_watched_beside_its_certificate() {
    // BOTH HALVES, OR THE PAIR ROTATES HALF-WATCHED. kubelet swaps a mount
    // atomically, so a set holding only the certificate still fires on an
    // ordinary rotation — but a deployment that rewrites the key alone would
    // pass unnoticed, and this is the assertion that says so out loud.
    let mount = mount();
    let listener = listener(&mount);
    let config = configuration();

    let inputs = rotate::watch_set(Some(&listener), &mount.at("password"), None, &config);

    assert!(watched(&inputs).contains(&"tls-key.pem".to_string()));
    assert!(watched(&inputs).contains(&"tls.pem".to_string()));
}

/// THE CLIENT CA IS WATCHED EXACTLY WHEN IT IS READ (ADR-0523, card B-U5). A
/// verifying listener bakes the authority into its acceptor at boot, so a
/// rotated CA bundle that nothing watched would keep verifying callers
/// against the old authority until some unrelated restart. Under `off` the
/// file is neither read nor watched, so the two sets differ by that one file.
#[test]
fn the_client_ca_is_watched_exactly_when_a_mode_verifies() {
    let mount = mount();
    let config = configuration();

    for mode in ["required", "optional"] {
        let verifying = listener_with(&mount, mode);
        let inputs = rotate::watch_set(Some(&verifying), &mount.at("password"), None, &config);
        assert!(
            watched(&inputs).contains(&"client-ca.pem".to_string()),
            "a verifying mode must watch the client CA it read"
        );
    }

    let off = listener(&mount);
    let inputs = rotate::watch_set(Some(&off), &mount.at("password"), None, &config);
    assert!(
        !watched(&inputs).contains(&"client-ca.pem".to_string()),
        "`off` reads no client CA, so it must watch none"
    );
}

#[test]
fn the_leaf_is_what_the_expiry_gauge_would_carry_and_never_the_issuer() {
    // cert-manager writes the leaf FIRST and the chain after it. An
    // implementation that parsed the last certificate in the file would report an
    // expiry a decade out — a plausible number, and the wrong one.
    let mount = mount();
    let listener = listener(&mount);
    let config = configuration();

    let inputs = rotate::watch_set(Some(&listener), &mount.at("password"), None, &config);

    assert_eq!(
        inputs.not_after(Presented::Serving),
        Some(LEAF_NOT_AFTER),
        "the served leaf's expiry, not the authority's"
    );
}

#[test]
fn a_cleartext_tag_db_still_watches_its_database_password() {
    // **THE DEPLOYMENT THIS ESTATE ACTUALLY RUNS.** The listener's TLS is opt-in
    // and off by every chart default, so a watch set admitting only transport
    // material would hold only the mounted configuration document here (step
    // 2a) — never nothing, now that both the password and that document are
    // unconditional members.
    //
    // The password is the member with no other signal: it is read once and baked
    // into a pool that outlives every reconnect, so a rotated Secret breaks
    // nothing until some later reconnect, in a pod nobody is looking at.
    let mount = mount();
    let config = configuration();

    let inputs = rotate::watch_set(None, &mount.at("password"), None, &config);

    assert_eq!(watched(&inputs), vec!["password", "shared.yaml"]);
    assert!(
        !inputs.is_empty(),
        "a cleartext deployment must still be watching something"
    );
}

#[test]
fn an_unconfigured_engine_authority_contributes_nothing_rather_than_a_missing_file() {
    // `DB_SSL_CA_FILE` is optional — a deployment trusting the public web roots
    // names none. `Option<&Path>: Material` folds an absent one to nothing, so
    // there is no branch at the call site and no phantom path in the set.
    let mount = mount();
    let config = configuration();

    let with = rotate::watch_set(
        None,
        &mount.at("password"),
        Some(&mount.at("db-ca.pem")),
        &config,
    );
    let without = rotate::watch_set(None, &mount.at("password"), None, &config);

    assert_eq!(watched(&with), vec!["db-ca.pem", "password", "shared.yaml"]);
    assert_eq!(watched(&without), vec!["password", "shared.yaml"]);
}

// ---------------------------------------------------------------------------
// THE CHART AND THE BINARY HAVE TO AGREE, and nothing else in CI checks that.
// The test below reads the deployment template at COMPILE TIME, so a chart
// edit that breaks the agreement turns a test red here rather than a pod red
// in the cluster, and a rename inside `yadgar-lifecycle` turns this red
// instead.
//
// STEP 2B (MIGRATION_NOTES.md, ADR-0569/ADR-0570) deleted the chart's two
// TLS_ROTATION_* environment variables, and with them the guard test that kept
// the chart rendering both for the OLD binary while this release's digest was
// still in flight to `yadgarhq/argocd`. That guard's job ended the moment the
// digest landed; it is not a coupling this binary needs to keep passing.
// ---------------------------------------------------------------------------

/// The template this service is deployed from, read at COMPILE TIME so this can
/// run in any environment `cargo test` does.
const DEPLOYMENT: &str = include_str!("../chart/templates/deployment.yaml");

#[test]
fn the_chart_mounts_the_shared_configmap_where_this_binary_looks_for_it() {
    let mounted = Configuration::mounted();
    let shared_dir = mounted
        .path()
        .parent()
        .expect("the mounted document has a parent directory")
        .display()
        .to_string();

    assert!(
        DEPLOYMENT
            .lines()
            .any(|line| line.trim() == format!("mountPath: {shared_dir}")),
        "yadgar_lifecycle::rotate::Configuration::mounted() reads {}, but no volumeMount in \
         this chart's deployment.yaml names {shared_dir} as its mountPath — a pod would exit \
         at boot naming a path this chart never mounts",
        mounted.path().display()
    );
}
