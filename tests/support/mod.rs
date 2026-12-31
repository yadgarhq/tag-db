//! The shared fixture.
//!
//! Each test gets its own database, named by the caller, so the suite
//! parallelises without two tests racing on one schema. EVERY name passes
//! [`assert_test_db_name`] before anything is created: the fleet runs this suite
//! against a shared engine and drops databases by the prefix
//! `.fleet-test-db.json` declares, so a name outside it would be left behind or,
//! worse, collide with another repository's.
#![allow(dead_code)]

use sqlx::{Connection, MySqlPool};
use yadgar_tag_db::{schema, service::TagDb};

/// The prefix `.fleet-test-db.json` declares, read from the file rather than
/// restated, so the guard and the declaration cannot drift apart.
pub fn test_db_prefix() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/.fleet-test-db.json");
    let text = std::fs::read_to_string(path).expect(".fleet-test-db.json is readable");
    let marker = "\"test_db_prefix\"";
    let after = &text[text.find(marker).expect("test_db_prefix is declared") + marker.len()..];
    let value = after
        .split('"')
        .nth(1)
        .expect("test_db_prefix has a string value");
    value.to_string()
}

/// Refuse a per-test database name outside the declared prefix.
///
/// PURE apart from reading the file, and called before any connection, so a
/// test can prove the refusal without an engine.
pub fn assert_test_db_name(name: &str) {
    let prefix = test_db_prefix();
    assert!(
        name.starts_with(&prefix),
        "per-test database {name:?} must start with {prefix:?} (.fleet-test-db.json)"
    );
}

/// The pool size every fixture is built with. Stated, never inherited from
/// sqlx's default, and above `store`'s `MIN_CONNECTIONS` of two so migration
/// keeps the two connections it holds at once.
const FIXTURE_POOL_SIZE: u32 = 4;

pub fn dsn() -> String {
    std::env::var("YADGAR_TEST_DSN")
        .expect("YADGAR_TEST_DSN is unset; these tests assert what a real MariaDB does")
}

/// The DSN with any trailing `/database` removed.
///
/// Split on the first `/` AFTER the scheme, never the last one anywhere: a
/// rsplit finds the second slash of `mysql://` when the DSN names no database,
/// and silently builds `mysql://<db>` — a URL with the database in the host
/// position, which fails to connect for a reason nothing in the error mentions.
/// [`base`], for a test that opens a pool of its own beside the fixture's.
pub fn base_dsn() -> String {
    base()
}

fn base() -> String {
    let dsn = dsn();
    let after_scheme = dsn.find("://").map(|i| i + 3).unwrap_or(0);
    match dsn[after_scheme..].find('/') {
        Some(i) => dsn[..after_scheme + i].to_string(),
        None => dsn,
    }
}

/// A service and the pool behind it, dropped and recreated per test.
///
/// The POOL is exposed deliberately: schema assertions, and the S4 fixtures
/// that need a row no S4 RPC can write (an ALIAS, a RETIRED or a prefix row),
/// reach the table directly.
pub struct World {
    pub db: TagDb,
    pub pool: MySqlPool,
    /// The version `apply` reported, which is what "migrations 1-4 apply"
    /// means: the ledger's answer, not a count of tables.
    pub applied: u64,
}

impl World {
    /// A fresh database named `name`, migrated to head through the same
    /// `migrate::apply` call `main` makes.
    pub async fn fresh(name: &str) -> Self {
        Self::with_pool_size(name, FIXTURE_POOL_SIZE).await
    }

    /// The same service against a pool of exactly `max_connections`, for the
    /// tests whose subject is contention: they name their own number, so a
    /// change to the fixture default cannot quietly stop them racing.
    pub async fn with_pool_size(name: &str, max_connections: u32) -> Self {
        assert_test_db_name(name);
        let mut root = sqlx::MySqlConnection::connect(&dsn())
            .await
            .expect("connect");
        for stmt in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            // AUDIT: `name` is a literal in the calling test file, checked above.
            sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
                .execute(&mut root)
                .await
                .expect("ddl");
        }
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(max_connections)
            .connect(&format!("{}/{name}", base()))
            .await
            .expect("pool");
        let applied =
            yadgar_store::migrate::apply(&pool, &schema::migrations().expect("set"), &lock())
                .await
                .expect("migrate");
        Self {
            db: TagDb::new(pool.clone()),
            pool,
            applied,
        }
    }

    /// The same service against ONE connection that waits `acquire_timeout`
    /// for it: the pool the ADR-1019 deadline tests exhaust by holding it.
    ///
    /// Migrated on the fixture pool first and then swapped: migration holds
    /// two connections at once (`store`'s `MIN_CONNECTIONS`), so a one-wide
    /// pool cannot migrate its own database.
    pub async fn exhaustible(name: &str, acquire_timeout: std::time::Duration) -> Self {
        let migrated = Self::fresh(name).await;
        migrated.pool.close().await;
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(acquire_timeout)
            .connect(&format!("{}/{name}", base()))
            .await
            .expect("pool");
        Self {
            db: TagDb::new(pool.clone()),
            pool,
            applied: migrated.applied,
        }
    }
}

// The row-level helpers the S4 suites share: seeding rows the RPCs under test
// cannot create yet (an ALIAS needs S5's curation), and reading a row back to
// assert what a call counted.
mod rows;
#[allow(unused_imports)]
pub use rows::*;

/// The migration lock as `main` builds it, with the chart's shipped wait.
/// Stated in the TEST because `yadgar-store` has no default for it (ADR-0569).
pub fn lock() -> yadgar_store::migrate::LockOptions {
    yadgar_store::migrate::LockOptions::new(60).expect("60 seconds is a wait")
}

// ══════════════════════════════════════════════════════════════════════════
// RUNNING THE REAL BINARY (ledger 748, `tests/exit_chain.rs`). Shaped to match
// `yadgarhq/project-db#54`'s own copy of this harness rather than
// `yadgarhq/task`'s — project-db is the sibling `-db` twin whose
// `rotate::watch_set` is the SAME shape this repository's is (listener TLS,
// the database credential, `database.sslCaSecret`'s authority, and the
// mounted schedule document), and its harness is the one already measured
// green against both exit_chain cases in CI. `task` dials no engine before it
// listens, which is NOT true here — see `BOOT_DEADLINE`.
//
// THE MOUNT NAMESPACE IS STILL NEEDED: this binary's own `rotate::
// Configuration::mounted()` is `yadgar_lifecycle::rotate::Configuration::
// mounted`, the same function `task` and `project-db` both call, and it reads
// `/etc/yadgar/config/shared/shared.yaml` unconditionally with no environment
// override. A test cannot write under the host's `/etc`, so every run goes
// through `unshare -rm`, which gives the binary a private mount table in
// which `/etc` is an overlay over the real one, with the document's
// directory bind-mounted into it — the same shape kubelet gives a ConfigMap
// volume, and the only one that lets a test rewrite the file from OUTSIDE the
// namespace afterwards.
//
// NO PROBE, NO SKIP. If the runner forbids unprivileged user namespaces,
// `mount` fails, the script exits non-zero before the binary starts, and
// every wait below reports that with the captured stderr.
// ══════════════════════════════════════════════════════════════════════════

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The binary under test.
pub const BIN: &str = env!("CARGO_BIN_EXE_yadgar-tag-db");

/// The rotation schedule every run is given: poll each second, no splay. A
/// rewrite is therefore noticed within one second and acted on at once.
pub const FIXTURE: &str = "tlsRotation:\n  pollSeconds: 1\n  splayMaxSeconds: 0\n";

/// The poll and splay in [`FIXTURE`], for deadlines derived from them.
pub const POLL: Duration = Duration::from_secs(1);
pub const SPLAY_MAX: Duration = Duration::from_secs(0);

/// What every deadline adds on top of the time the binary is allowed.
/// Generous, because a shared CI runner is slow, a probe and a migration are
/// both real round trips to the engine, and the waits it bounds are seconds
/// long regardless.
pub const MARGIN: Duration = Duration::from_secs(10);

/// How long a boot may take to reach its "listening" line. Longer than
/// `task`'s own: this binary probes AND migrates a real engine before it
/// opens a socket, neither of which a passthrough service does.
pub const BOOT_DEADLINE: Duration = Duration::from_secs(30);

/// The script `unshare` runs. Paths arrive as positional arguments — `$1` the
/// per-test root, `$2` the binary — rather than interpolated into the text.
///
/// The overlay's upper and work directories live on a tmpfs mounted INSIDE the
/// namespace, over `$1/upper`. On disk, tearing the namespace down unmounts
/// the overlay and syncs its upper filesystem, and the process cannot be
/// reaped until that finishes: 1 s to 15 s under dirty-page load, against
/// milliseconds on tmpfs (yaadgar 1162). `-o volatile` is not needed: a tmpfs
/// can be mounted in a user namespace, and it has nothing to sync.
const SCRIPT: &str = r#"set -e
mount -t tmpfs tmpfs "$1/upper"
mkdir "$1/upper/u" "$1/upper/w"
mount -t overlay overlay -o "lowerdir=/etc,upperdir=$1/upper/u,workdir=$1/upper/w" /etc
mkdir -p /etc/yadgar/config/shared
mount --bind "$1/shared" /etc/yadgar/config/shared
exec "$2""#;

/// `user, password, host, port` out of `mysql://user:password@host:port[/db]`
/// — [`dsn`]'s own format, stated here rather than imported because nothing
/// in this crate parses a DSN. PURE.
///
/// NEVER `{dsn}` IN A PANIC MESSAGE: it carries the credential
/// `YADGAR_TEST_DSN` names, and a panic message is exactly the kind of text
/// that ends up in a captured test log. Every message below names the SHAPE
/// that is missing and never the value that failed to produce it.
fn parse_dsn(dsn: &str) -> (String, String, String, u16) {
    let rest = dsn
        .strip_prefix("mysql://")
        .expect("YADGAR_TEST_DSN must start with mysql://");
    let (creds, host_port) = rest
        .split_once('@')
        .expect("YADGAR_TEST_DSN must carry user:password@host:port");
    let (user, password) = creds.split_once(':').unwrap_or((creds, ""));
    let host_port = host_port.split('/').next().unwrap_or(host_port);
    let (host, port) = host_port
        .split_once(':')
        .expect("YADGAR_TEST_DSN must carry host:port");
    (
        user.to_string(),
        password.to_string(),
        host.to_string(),
        port.parse()
            .expect("YADGAR_TEST_DSN's port must be a number"),
    )
}

/// A throwaway database this process creates and the SPAWNED BINARY migrates
/// into — `World::build`'s own DDL, without opening a pool here: the binary
/// owns that pool, not this test.
pub async fn fresh_boot_database(name: &str) {
    assert_test_db_name(name);
    let mut root = sqlx::MySqlConnection::connect(&dsn())
        .await
        .expect("connect to create the boot fixture's database");
    for stmt in [
        format!("DROP DATABASE IF EXISTS {name}"),
        format!("CREATE DATABASE {name}"),
    ] {
        // AUDIT: `name` is a literal at every call site in this test target.
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(&mut root)
            .await
            .expect("ddl");
    }
}

/// The environment the chart's `deployment.yaml` renders for a CLEARTEXT
/// deployment against a real engine, with loopback listeners.
///
/// Port 0 on both listeners, because the cases in a target run in parallel.
/// `DB_HOST`/`DB_PORT`/`DB_USER` and the password come straight out of
/// [`YADGAR_TEST_DSN`][dsn] — the same engine every other integration test in
/// this crate already migrates against — so this harness introduces no
/// second source for "which database is real". `password_file` is written by
/// the caller and handed back here only as a path: `CredentialSource::
/// SecretFile` reads it directly and has no mount requirement of its own,
/// unlike the rotation document.
pub fn boot_cleartext_env(db_name: &str, password_file: &Path) -> Vec<(String, String)> {
    let (user, password, host, port) = parse_dsn(&dsn());
    std::fs::write(password_file, &password).expect("the boot fixture's password file");
    cleartext_env_for(user, host, port, db_name, password_file)
}

/// [`boot_cleartext_env`]'s variables for an engine at `host:port`, with no
/// engine behind them: the part of the environment that does not come from
/// [`YADGAR_TEST_DSN`][dsn], for a refusal reached before the first probe
/// (yaadgaar #1486). `password_file` is only named, never written.
///
/// [dsn]: dsn
pub fn cleartext_env_for(
    user: String,
    host: String,
    port: u16,
    db_name: &str,
    password_file: &Path,
) -> Vec<(String, String)> {
    vec![
        ("DB_HOST".to_string(), host),
        ("DB_PORT".to_string(), port.to_string()),
        ("DB_NAME".to_string(), db_name.to_string()),
        ("DB_USER".to_string(), user),
        (
            "DB_PASSWORD_FILE".to_string(),
            password_file.display().to_string(),
        ),
        // SMALL ON PURPOSE: this harness opens one pool against one throwaway
        // database, never the sizes a chart renders for a real deployment.
        ("DB_MAX_CONNECTIONS".to_string(), "4".to_string()),
        ("REPLICAS".to_string(), "1".to_string()),
        ("DB_ENGINE_MAX_CONNECTIONS".to_string(), "200".to_string()),
        // CARD C-DB2 (ADR-0837, ADR-0849): no compiled-in default in
        // `yadgar-store` any more, so this harness has to state them like
        // every other knob here. Small and short, same reasoning as
        // `DB_MAX_CONNECTIONS` above — one pool against one throwaway
        // database, never a real deployment's sizes.
        ("DB_ENGINE_OPERATOR_RESERVE".to_string(), "5".to_string()),
        ("DB_ACQUIRE_TIMEOUT_SECONDS".to_string(), "5".to_string()),
        ("DB_IDLE_TIMEOUT_SECONDS".to_string(), "60".to_string()),
        ("DB_MAX_LIFETIME_SECONDS".to_string(), "60".to_string()),
        // The fixture engine speaks no TLS; `disabled` is `parse_ssl_mode`'s
        // own word for that, distinct from the listener's `LISTEN_TLS_ENABLED`
        // below.
        ("DB_SSL_MODE".to_string(), "disabled".to_string()),
        (
            "DB_MIGRATION_LOCK_TIMEOUT_SECONDS".to_string(),
            "60".to_string(),
        ),
        ("LISTEN".to_string(), "127.0.0.1:0".to_string()),
        ("METRICS_LISTEN".to_string(), "127.0.0.1:0".to_string()),
        ("LISTEN_TLS_ENABLED".to_string(), "0".to_string()),
        // REQUIRED BESIDE THE SWITCH since B-U5 (ADR-0854): a cleartext
        // listener still refuses to boot without a stated client-auth mode,
        // and `off` is the only mode a cleartext listener accepts.
        ("LISTEN_TLS_CLIENT_AUTH".to_string(), "off".to_string()),
        // THE FIVE LISTENER LIMITS (ADR-1006, yaadgaar #218). The library has no
        // default for any of them, so the binary refuses to boot when one is
        // absent. These are the chart's shipped defaults.
        (
            "LISTEN_MAX_CONCURRENT_STREAMS".to_string(),
            "256".to_string(),
        ),
        (
            "LISTEN_KEEPALIVE_INTERVAL_SECS".to_string(),
            "30".to_string(),
        ),
        (
            "LISTEN_KEEPALIVE_TIMEOUT_SECS".to_string(),
            "10".to_string(),
        ),
        (
            "LISTEN_MAX_HEADER_LIST_BYTES".to_string(),
            "16384".to_string(),
        ),
        (
            "LISTEN_MAX_CONNECTION_AGE_SECS".to_string(),
            "1800".to_string(),
        ),
    ]
}

/// One line the binary wrote, and which stream it came from.
enum Line {
    Out(String),
    Err(String),
}

/// The binary, running in its own mount namespace, with its output pumped.
pub struct Booted {
    child: Child,
    lines: Receiver<Line>,
    seen: Vec<String>,
    root: PathBuf,
}

impl Booted {
    /// Start the binary with exactly `vars` (and `PATH`) in its environment.
    pub fn start(vars: &[(String, String)]) -> Self {
        let root = fresh_root();
        // `unshare`, `mount` and `sh` are found on the caller's PATH; on some
        // hosts none of them is under /usr/bin. A rig with no PATH fails here
        // rather than guessing one.
        let path = std::env::var_os("PATH").expect("the test runner must have a PATH");
        let mut child = Command::new("unshare")
            .args(["-rm", "sh", "-c", SCRIPT, "sh"])
            .arg(&root)
            .arg(BIN)
            .env_clear()
            .env("PATH", path)
            .envs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("`unshare` could not be started: {e}"));

        // ONE THREAD PER STREAM, pumping for the life of the child. Reading
        // only until the "listening" line would leave the pipe to fill and
        // the binary to block on its next log line.
        let (tx, lines) = mpsc::channel();
        let out = child.stdout.take().expect("stdout was piped");
        let err = child.stderr.take().expect("stderr was piped");
        let tx_err = tx.clone();
        std::thread::spawn(move || pump(out, move |l| tx.send(Line::Out(l)).is_ok()));
        std::thread::spawn(move || pump(err, move |l| tx_err.send(Line::Err(l)).is_ok()));

        Self {
            child,
            lines,
            seen: Vec::new(),
            root,
        }
    }

    /// The binary's pid. `exec` all the way down makes it the direct child.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Wait for a line satisfying `matches`, or fail on `deadline`.
    ///
    /// A child whose output ends first — it exited, or the mount namespace was
    /// refused and it never started — fails at once with what it printed,
    /// rather than as a timeout.
    pub fn wait_for_line(
        &mut self,
        what: &str,
        deadline: Duration,
        matches: impl Fn(&str) -> bool,
    ) -> String {
        let until = Instant::now() + deadline;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(Line::Out(l) | Line::Err(l)) => {
                    self.seen.push(l.clone());
                    if matches(&l) {
                        return l;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.fail(&format!("waited {deadline:?} for {what}; it never came"))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self.reap(Duration::from_secs(5));
                    self.fail(&format!(
                        "the binary's output ended before {what} ({})",
                        describe(status)
                    ))
                }
            }
        }
    }

    /// Wait for the boot to reach the line `main` logs once the signal
    /// handlers are armed and the server is spawned.
    pub fn wait_until_listening(&mut self) {
        self.wait_for_line("the \"tag-db listening\" line", BOOT_DEADLINE, |l| {
            l.contains("\"tag-db listening\"")
        });
    }

    /// Send SIGTERM, the way kubelet ends a pod.
    pub fn terminate(&mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.pid().to_string()])
            .status()
            .unwrap_or_else(|e| panic!("`kill` could not be started: {e}"));
        if !status.success() {
            self.fail(&format!("`kill -TERM` failed: {status}"));
        }
    }

    /// Wait for the process to exit, or fail on `deadline`.
    pub fn wait_for_exit(&mut self, what: &str, deadline: Duration) -> ExitStatus {
        match self.reap(deadline) {
            Some(status) => {
                self.drain_lines();
                status
            }
            None => self.fail(&format!(
                "waited {deadline:?} for the process to exit {what}; it was still running"
            )),
        }
    }

    /// Replace the mounted `shared.yaml` the way kubelet replaces a projected
    /// file: write a sibling, then rename it over the original.
    pub fn rewrite_shared(&self, contents: &str) {
        let dir = self.root.join("shared");
        let staged = dir.join(".shared.yaml.next");
        std::fs::write(&staged, contents).expect("the staged document must be written");
        std::fs::rename(&staged, dir.join("shared.yaml"))
            .expect("the staged document must replace the mounted one");
    }

    /// Every line the binary has written so far.
    pub fn seen(&self) -> &[String] {
        &self.seen
    }

    /// Fail the test: kill the child, then panic with everything it printed.
    pub fn fail(&mut self, why: &str) -> ! {
        // Read the child's state BEFORE the kill: a process still running at a
        // deadline is either stuck in teardown (state D) or doing real work.
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.child.id()))
            .unwrap_or_else(|e| format!("unreadable: {e}"));
        let why = format!(
            "{why}\n--- /proc/{}/stat ---\n{}",
            self.child.id(),
            stat.trim_end()
        );
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.drain_lines();
        panic!(
            "{why}\n--- everything the binary wrote ---\n{}",
            self.seen.join("\n")
        );
    }

    fn reap(&mut self, deadline: Duration) -> Option<ExitStatus> {
        let until = Instant::now() + deadline;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() >= until => return None,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("the child could not be waited on: {e}"),
            }
        }
    }

    fn drain_lines(&mut self) {
        // The pumps end at EOF, which follows the exit closely; a short bound
        // keeps a stray grandchild holding the pipe from hanging the test.
        while let Ok(Line::Out(l) | Line::Err(l)) =
            self.lines.recv_timeout(Duration::from_millis(500))
        {
            self.seen.push(l);
        }
    }
}

impl Drop for Booted {
    fn drop(&mut self) {
        // A panicking test must not leave a server running.
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_root(&self.root);
    }
}

/// Run the binary to its refusal inside the same mount namespace [`Booted`]
/// uses, with `document` as the shared configuration document, and return its
/// stderr. For a refusal reached AFTER the mounted document is read and BEFORE
/// any engine is dialled (yaadgaar #1486): the binary must exit non-zero.
pub fn refusal_with_document(vars: &[(String, String)], document: &str) -> String {
    let root = fresh_root();
    std::fs::write(root.join("shared").join("shared.yaml"), document)
        .expect("the document must be written");
    let path = std::env::var_os("PATH").expect("the test runner must have a PATH");
    let out = Command::new("unshare")
        .args(["-rm", "sh", "-c", SCRIPT, "sh"])
        .arg(&root)
        .arg(BIN)
        .env_clear()
        .env("PATH", path)
        .envs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("`unshare` could not be started: {e}"));
    remove_root(&root);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success(),
        "a refused boot must exit non-zero: {:?}: {stderr}",
        out.status
    );
    stderr
}

/// The exit status as a sentence that says whether a signal ended it.
pub fn describe(status: Option<ExitStatus>) -> String {
    match status {
        None => "still running".to_string(),
        Some(s) => format!("code {:?}, signal {:?}", s.code(), s.signal()),
    }
}

/// A per-test directory: the overlay's upper and work dirs, and the directory
/// bind-mounted as `/etc/yadgar/config/shared`.
fn fresh_root() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "yadgar-tag-db-exit-chain-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    for dir in ["upper", "work", "shared"] {
        std::fs::create_dir_all(root.join(dir)).expect("the test root must be created");
    }
    std::fs::write(root.join("shared").join("shared.yaml"), FIXTURE)
        .expect("the fixture document must be written");
    root
}

/// Best effort. Overlayfs leaves `work/work` with mode 0, so it is opened up
/// before the tree is removed.
fn remove_root(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(
        root.join("work").join("work"),
        std::fs::Permissions::from_mode(0o700),
    );
    let _ = std::fs::remove_dir_all(root);
}

fn pump(stream: impl Read, mut send: impl FnMut(String) -> bool) {
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        if !send(line) {
            return;
        }
    }
}
