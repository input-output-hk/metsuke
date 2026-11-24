//! Helpers for the server tests: keys, an envelope, the sealed form of one,
//! and the stores a test runs against.
//!
//! Every test target compiles the whole module, so a helper only one of them
//! needs reads as dead code in the others.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};

use metsuke_server::applications::ApplicationCode;
use metsuke_server::archive::{
    ArchiveError, Bytes, FilesystemArchive, Kind, List, ObjectName, ObjectStream, Page, Store,
    StoredSubmission,
};
use metsuke_server::authority::{Attributed, Signed};
use metsuke_server::config::{
    AbsolutePath, DeveloperConfig, HttpConfig, IngestConfig, LoopbackAddr, MetricsConfig,
};
use metsuke_server::developer::{Accounts, Developer, percent_decoded};
use metsuke_server::http::{self, Answer, Method, Request, SUBMIT_PATH};
use metsuke_server::instructions::Pages;
use metsuke_server::intake::Intake;
use metsuke_wire::envelope::{
    self, AgentId, Attestation, Envelope, Payload, PayloadLine, PoolId, Provenance, Scrape,
    SigningKey, SubmissionKey, TraceLine,
};
use metsuke_wire::fixtures;
use metsuke_wire::leios::LeiosSigningKey;
use time::OffsetDateTime;

/// The all-sevens test seed, matching the agent suite.
pub fn test_key() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32])
}

/// The machine every test submission says it came from.
pub fn test_agent_id() -> AgentId {
    AgentId::parse("test-relay").expect("a fixed name is a slug")
}

/// A trace line as the wire holds one: the node's object, parsed.
pub fn trace_line(line: &str) -> TraceLine {
    TraceLine::parse(line).unwrap_or_else(|error| panic!("{line:.60}: {error}"))
}

/// A second key, for the pool that did not sign.
pub fn other_key() -> SigningKey {
    SigningKey::from_bytes(&[9u8; 32])
}

pub fn pool_of(key: &SigningKey) -> PoolId {
    PoolId::from_cold_key(&key.verifying_key())
}

/// A ceiling wide enough that no test submission's header reaches it. A plain
/// number: `verify` and `audit` take the bound, not the config field.
pub const MAX_HEADER_BYTES: u64 = 4096;

/// The clock every test judges against; envelopes are stamped with it.
pub fn test_now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_755_000_000).unwrap()
}

pub fn envelope_for(key: &SigningKey, counter: u64) -> Envelope {
    envelope_at(key, counter, test_now())
}

/// An envelope stamped with a caller-chosen clock.
pub fn envelope_at(key: &SigningKey, counter: u64, now: OffsetDateTime) -> Envelope {
    envelope_carrying(
        key,
        counter,
        now,
        Payload::scrapes(vec![
            PayloadLine::scrape(&test_scrape(now), &provenance_of(key))
                .expect("a test scrape stamps"),
        ]),
    )
}

/// What every line of a submission from `key` is stamped with.
pub fn provenance_of(key: &SigningKey) -> Provenance {
    Provenance {
        pool_id: pool_of(key),
        agent_id: test_agent_id(),
    }
}

pub fn test_scrape(now: OffsetDateTime) -> Scrape {
    fixtures::block_number_scrape(now, 12_345)
}

/// The schema v2 envelope an agent collecting trace lines sends.
pub fn lines_envelope_at(
    key: &SigningKey,
    counter: u64,
    now: OffsetDateTime,
    lines: Vec<TraceLine>,
) -> Envelope {
    let stamp = provenance_of(key);
    envelope_carrying(
        key,
        counter,
        now,
        Payload::trace_lines(
            lines
                .iter()
                .map(|line| PayloadLine::trace_line(line, &stamp).expect("a parsed line stamps"))
                .collect(),
        ),
    )
}

pub fn envelope_carrying(
    key: &SigningKey,
    counter: u64,
    now: OffsetDateTime,
    payload: Payload,
) -> Envelope {
    Envelope::new(
        provenance_of(key),
        metsuke_server::CLIENT_VERSION.to_string(),
        counter,
        now,
        payload,
    )
}

/// An envelope naming `claimed`, header and lines alike, for the cases about a
/// submission whose header says a pool its signing key does not.
pub fn envelope_claiming(claimed: PoolId, counter: u64) -> Envelope {
    let now = test_now();
    let provenance = Provenance {
        pool_id: claimed,
        agent_id: test_agent_id(),
    };
    let line = PayloadLine::scrape(&test_scrape(now), &provenance).expect("a test scrape stamps");
    Envelope::new(
        provenance,
        metsuke_server::CLIENT_VERSION.to_string(),
        counter,
        now,
        Payload::scrapes(vec![line]),
    )
}

/// The wire bytes and the attestation a client would send for this envelope.
pub fn seal(key: &SigningKey, envelope: &Envelope) -> (Vec<u8>, Attestation) {
    seal_with(&SubmissionKey::ColdKey(key.clone()), envelope)
}

/// The same under whichever scheme the key is, for the tests that care which.
pub fn seal_with(key: &SubmissionKey, envelope: &Envelope) -> (Vec<u8>, Attestation) {
    envelope::seal(key, envelope, 0).unwrap()
}

/// A Leios key from a fixed seed. It names no pool, so what a submission it
/// signed is for comes from the roster the test pairs it with (ADR 0011).
pub fn test_leios_key(seed: u8) -> SubmissionKey {
    SubmissionKey::LeiosKey(
        LeiosSigningKey::from_bytes(&[seed; 32]).expect("a fixed seed is a scalar"),
    )
}

/// A Leios key's public half as a roster lists it: uncompressed, the way the
/// ledger writes it, and not the compressed form `public_key_hex` sends.
pub fn registered_hex(key: &SubmissionKey) -> String {
    let SubmissionKey::LeiosKey(key) = key else {
        panic!("a roster lists Leios keys, and {key:?} is not one");
    };
    metsuke_wire::hex::encode(&key.public_key().to_registered())
}

/// Assemble the headers-and-body pair the intake takes, for the pool the
/// headers claim. `Attributed::filed` and not `decode`, because a test states
/// the pair and the pool it is against directly.
pub fn submission(attestation: Attestation, pool_id: PoolId, wire_bytes: &[u8]) -> Signed<'_> {
    Attributed::filed(attestation, pool_id).over(wire_bytes)
}

/// The same for a cold key, which needs no pool stated: it derives one.
pub fn cold_submission(attestation: Attestation, wire_bytes: &[u8]) -> Signed<'_> {
    let pool_id = attestation
        .attributes()
        .expect("a cold key derives its pool");
    submission(attestation, pool_id, wire_bytes)
}

/// The pair a cold key would present over bytes a test wrote itself, for the
/// bodies that are not sealed envelopes.
pub fn attested(key: &SigningKey, wire_bytes: &[u8]) -> Attestation {
    SubmissionKey::ColdKey(key.clone()).attest(wire_bytes)
}

/// The application code every test pool is allowlisted against.
pub fn test_code() -> ApplicationCode {
    ApplicationCode::parse("MUSA-0000").expect("the test code is well formed")
}

/// The allowlist as the config holds it: pool against the code it came in on.
pub fn allowlist(allowed: &[PoolId]) -> BTreeMap<PoolId, ApplicationCode> {
    allowed
        .iter()
        .map(|pool_id| (*pool_id, test_code()))
        .collect()
}

/// The same allowlist as the inline TOML table a config file holds.
pub fn allowlist_toml(allowed: &BTreeMap<PoolId, ApplicationCode>) -> String {
    let pairs: Vec<String> = allowed
        .iter()
        .map(|(pool_id, code)| format!("{pool_id} = \"{code}\""))
        .collect();
    format!("{{ {} }}", pairs.join(", "))
}

/// The config file a spawned server reads, section by section.
/// `server_toml` is what the suite runs on, and a test exercising one section
/// replaces that field alone. Sections are rendered from the structs the
/// server loads them back into, and no config field has a default, so a field
/// added to `config.rs` and not to a renderer here stops every binary test at
/// load rather than passing on a value nobody set.
pub struct ServerToml {
    pub listen: String,
    pub public_url: String,
    pub http: String,
    pub archive: String,
    pub ingest: String,
    pub developer: String,
    pub metrics: String,
    /// `[downloads]` as the file holds it, and `None` where the deployment
    /// offers no build, which is the section's own default and what the rest
    /// of the suite runs on.
    pub downloads: Option<String>,
}

/// What the suite's configs advertise as this server's address. One value, so a
/// test about a rendered page and a test about a config agree on it.
pub const PUBLIC_URL: &str = "https://metsuke.example.org";

pub fn public_url() -> url::Url {
    PUBLIC_URL.parse().expect("the suite's public URL parses")
}

/// The builds a test server offers. Stand-ins rather than real ones: what a
/// test asserts is that the page links what the server serves and that the
/// bytes come back unaltered, neither of which needs a cross build.
///
/// Both sets, because the deployed profile serves both: the agents the
/// quickstart hands a pool, and the fetch tool the analysis page hands a
/// developer. A test about one page's branch passes its own set instead.
pub fn test_binaries() -> Vec<metsuke_server::instructions::Binary> {
    metsuke_server::instructions::BINARIES
        .iter()
        .chain(metsuke_server::instructions::FETCH_BINARIES.iter())
        .enumerate()
        .map(|(at, name)| metsuke_server::instructions::Binary {
            name: name.to_string(),
            bytes: vec![at as u8; 8],
        })
        .collect()
}

/// The pages over the builds a test offers. Only a name served twice refuses,
/// and none of these sets holds one, so unwrapping is the whole of what a test
/// has to say about it. `a_download_named_after_a_shipped_file_is_refused` is
/// where the refusal itself is asserted.
pub fn pages_of(binaries: Vec<metsuke_server::instructions::Binary>) -> Pages {
    metsuke_server::instructions::pages(&public_url(), binaries)
        .expect("the shipped files and a test's builds share no name")
}

/// The pages a test server serves: this suite's public URL and both build sets.
pub fn test_pages() -> Pages {
    pages_of(test_binaries())
}

/// A whole config over an archive under `dir`, on a kernel-chosen port, with
/// every limit wide enough that only the check under test can fire.
pub fn server_toml(dir: &Path, allowed: &[PoolId]) -> ServerToml {
    ServerToml {
        listen: "127.0.0.1:0".to_string(),
        public_url: PUBLIC_URL.to_string(),
        http: http_toml(&permissive_http()),
        archive: filesystem_archive(&dir.join("archive")),
        ingest: ingest_toml(&permissive_config(allowed)),
        developer: developer_toml(dir),
        metrics: metrics_toml(&permissive_metrics()),
        downloads: None,
    }
}

/// `[downloads]` as the file holds it: the name a build is served under, to
/// the path it is at on this host.
pub fn downloads_toml(offered: &[(&str, &Path)]) -> String {
    let lines: Vec<String> = offered
        .iter()
        .map(|(name, path)| format!("\"{name}\" = \"{}\"", path.display()))
        .collect();
    format!("[downloads]\n{}\n", lines.join("\n"))
}

/// Transport limits wide enough that only the check under test can fire. The
/// timeouts are bounded rather than unlimited, so a regression fails a test
/// rather than hanging it.
pub fn permissive_http() -> HttpConfig {
    HttpConfig {
        idle_timeout_ms: nonzero_u64(10_000),
        read_timeout_ms: nonzero_u64(10_000),
        write_timeout_ms: nonzero_u64(10_000),
        max_concurrent_requests: nonzero_u32(64),
    }
}

/// `[http]` as the file holds it. Destructured for the same reason
/// `ingest_toml` is: a field added to `HttpConfig` and not here does not
/// compile.
pub fn http_toml(config: &HttpConfig) -> String {
    let HttpConfig {
        idle_timeout_ms,
        read_timeout_ms,
        write_timeout_ms,
        max_concurrent_requests,
    } = config;
    format!(
        "[http]
idle_timeout_ms = {idle_timeout_ms}
read_timeout_ms = {read_timeout_ms}
write_timeout_ms = {write_timeout_ms}
max_concurrent_requests = {max_concurrent_requests}
"
    )
}

/// `[metrics]` on a kernel-chosen port. The deadline is bounded for the
/// reason `permissive_http` gives; four versions is what the version tests
/// count against.
pub fn permissive_metrics() -> MetricsConfig {
    MetricsConfig {
        listen: LoopbackAddr::localhost(0),
        connection_timeout_ms: nonzero_u64(10_000),
        versions_per_pool: versions_per_pool(),
    }
}

/// What every intake a test builds holds per pool.
pub fn versions_per_pool() -> NonZeroUsize {
    NonZeroUsize::new(4).expect("four is not zero")
}

/// `[metrics]` as the file holds it, destructured as `http_toml` is.
pub fn metrics_toml(config: &MetricsConfig) -> String {
    let MetricsConfig {
        listen,
        connection_timeout_ms,
        versions_per_pool,
    } = config;
    format!(
        "[metrics]
listen = \"{}\"
connection_timeout_ms = {connection_timeout_ms}
versions_per_pool = {versions_per_pool}
",
        listen.get()
    )
}

impl ServerToml {
    pub fn render(&self) -> String {
        [
            format!("listen = \"{}\"", self.listen),
            format!("public_url = \"{}\"", self.public_url),
            self.http.clone(),
            self.archive.clone(),
            self.ingest.clone(),
            self.developer.clone(),
            self.metrics.clone(),
        ]
        .into_iter()
        .chain(self.downloads.clone())
        .collect::<Vec<String>>()
        .join("\n")
    }

    /// Write the file and hand back its path, which is what `--config` takes.
    pub fn write(&self, dir: &Path) -> PathBuf {
        let path = dir.join("server.toml");
        std::fs::write(&path, self.render()).unwrap();
        path
    }
}

pub fn filesystem_archive(root: &Path) -> String {
    format!("[archive.filesystem]\nroot = \"{}\"\n", root.display())
}

/// `[ingest]` as the file holds it, from the struct it loads back into. The
/// destructure is the drift check: a field added to `IngestConfig` and not to
/// this renderer does not compile.
pub fn ingest_toml(config: &IngestConfig) -> String {
    let IngestConfig {
        allowlist,
        max_body_bytes,
        max_header_bytes,
        max_timestamp_skew_secs,
        rate_limit_uploads,
        rate_limit_uploads_total,
        rate_limit_window_secs,
        leios_roster,
    } = config;
    format!(
        "[ingest]
allowlist = {allowlist}
max_body_bytes = {max_body_bytes}
max_header_bytes = {max_header_bytes}
max_timestamp_skew_secs = {max_timestamp_skew_secs}
rate_limit_uploads = {rate_limit_uploads}
rate_limit_uploads_total = {rate_limit_uploads_total}
rate_limit_window_secs = {rate_limit_window_secs}
{roster}",
        allowlist = allowlist_toml(allowlist),
        roster = match leios_roster {
            None => String::new(),
            Some(path) => format!(
                "leios_roster = \"{}\"
",
                path.as_path().display()
            ),
        },
    )
}

/// Limits wide enough that only the check under test can fire.
pub fn permissive_config(allowed: &[PoolId]) -> IngestConfig {
    IngestConfig {
        allowlist: allowlist(allowed),
        max_body_bytes: nonzero_u64(1024 * 1024),
        max_header_bytes: nonzero_u64(MAX_HEADER_BYTES),
        max_timestamp_skew_secs: nonzero_u32(u32::MAX),
        rate_limit_uploads: nonzero_u32(100),
        rate_limit_uploads_total: nonzero_u32(1000),
        rate_limit_window_secs: nonzero_u32(3600),
        leios_roster: None,
    }
}

/// An intake wired to a temporary directory, ready to submit to. The
/// directory is returned because dropping it deletes the archive.
pub fn intake_with(config: IngestConfig) -> (Intake<FilesystemArchive>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let archive = FilesystemArchive::new(&dir.path().join("archive"));
    (Intake::new(config, archive, None, versions_per_pool()), dir)
}

pub fn intake_for(pools: &[PoolId]) -> (Intake<FilesystemArchive>, tempfile::TempDir) {
    intake_with(permissive_config(pools))
}

/// What `serve` hands `http::answer`: an intake holding `config` over
/// `archive`, the suite's developer account, and the shipped pages. `dir` is
/// held because dropping it deletes what the account file and archive live in.
pub struct Answering<A: Store> {
    pub intake: Intake<A>,
    developer: Developer,
    pages: http::Pages,
    _dir: tempfile::TempDir,
}

impl<A: Store> Answering<A> {
    pub fn over(config: IngestConfig, archive: A, dir: tempfile::TempDir) -> Answering<A> {
        Answering {
            intake: Intake::new(config, archive, None, versions_per_pool()),
            developer: Developer::new(&developer_config(dir.path()), developer_accounts()),
            pages: http::Pages::from(test_pages()),
            _dir: dir,
        }
    }
}

impl<A: Store + Bytes + List> Answering<A> {
    pub fn answer(&self, request: Request) -> Answer {
        http::answer(&self.intake, &self.developer, &self.pages, request)
    }
}

/// `envelope` sealed by `key` and posted with the two ADR-0001 headers a
/// well-formed upload carries.
pub fn submission_request(key: &SigningKey, envelope: &Envelope) -> Request {
    let (body, attestation) = seal(key, envelope);
    Request {
        method: Method::Post,
        target: SUBMIT_PATH.to_string(),
        submission: Attributed::decode(
            Some(&metsuke_wire::hex::encode(&attestation.key_bytes())),
            Some(&metsuke_wire::hex::encode(&attestation.signature_bytes())),
            None,
        ),
        authorization: None,
        body,
    }
}

/// Permissive but for the freshness window, which `permissive_config` leaves
/// wide enough that no other test meets it.
pub fn skew_of(secs: u32, key: &SigningKey) -> IngestConfig {
    IngestConfig {
        max_timestamp_skew_secs: nonzero_u32(secs),
        ..permissive_config(&[pool_of(key)])
    }
}

/// Config limits are `NonZero`, and a test naming one wants the literal, not
/// the ceremony.
pub fn nonzero_u64(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("a test limit is never zero")
}

pub fn nonzero_u32(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("a test limit is never zero")
}

/// The submission `seal` produced, as the archive is asked to store it. The
/// name is stamped here, so a test that has to know the key holds it.
pub fn stored_submission<'a>(
    name: ObjectName,
    attestation: Attestation,
    wire_bytes: &'a [u8],
) -> StoredSubmission<'a> {
    StoredSubmission {
        name,
        attestation,
        wire_bytes,
    }
}

/// One object read whole off an archive. The download streams
/// (`archive::Bytes`), and a test comparing it to the bytes that were stored
/// wants both in hand.
pub fn read_object(archive: &impl Bytes, key: &str) -> Result<Vec<u8>, ArchiveError> {
    use std::io::Read as _;

    let mut stream = archive.reader(key)?;
    let mut bytes = Vec::new();
    stream
        .reader
        .read_to_end(&mut bytes)
        .expect("a test archive's object reads");
    Ok(bytes)
}

/// The name a submission from `key` received at `now` is filed under.
pub fn object_name(key: &SigningKey, now: OffsetDateTime, kind: Kind) -> ObjectName {
    ObjectName::stamped(now, pool_of(key), test_agent_id(), kind)
}

/// The shipped server config, with its placeholder pool id replaced. Loading
/// it is what keeps the file an operator copies from parsing, and reading the
/// tests' own values out of it is what keeps a field the server grows from
/// reaching the tests and the operator on different days.
pub fn example_config() -> String {
    include_str!("../../../../contrib/server.example.toml")
        .replace("pool1CHANGEME", &pool_of(&test_key()).to_bech32())
}

/// The example's `[archive.s3]` table: what precedes its header, its own body
/// lines, and what follows the blank line that ends it. Stopping there is what
/// keeps the commented-out filesystem block below out of every caller.
pub fn example_archive(example: &str) -> (&str, Vec<&str>, &str) {
    let (before, rest) = example
        .split_once("[archive.s3]\n")
        .expect("the example names an [archive.s3] section");
    let (table, after) = rest
        .split_once("\n\n")
        .expect("the table ends at a blank line");
    (before, table.lines().collect(), after)
}

/// That table with the endpoint and retry count a test needs.
pub fn example_s3_archive(endpoint: &str, put_retries: u32) -> String {
    let example = example_config();
    let (_, table, _) = example_archive(&example);
    let body: Vec<String> = table
        .iter()
        .map(|line| match line.split_once(" = ") {
            Some(("endpoint", _)) => format!("endpoint = \"{endpoint}\""),
            Some(("put_retries", _)) => format!("put_retries = {put_retries}"),
            // A test waits on these, so the operator-facing values would stall
            // the suite.
            Some(("request_timeout_ms", _)) => "request_timeout_ms = 5000".to_string(),
            Some(("put_retry_backoff_ms", _)) => "put_retry_backoff_ms = 10".to_string(),
            _ => line.to_string(),
        })
        .collect();
    format!("[archive.s3]\n{}\n", body.join("\n"))
}

/// What every test's credential file holds. One place, so the unit tests and
/// the spawned binary authenticate as the same accounts, and two of them so
/// nothing under test passes only because there is one.
pub const DEVELOPER_USER: &str = "metsuke-dev";
pub const DEVELOPER_PASSWORD: &str = "hunter2";
pub const OTHER_DEVELOPER_USER: &str = "other-dev";
pub const OTHER_DEVELOPER_PASSWORD: &str = "correct-horse";

/// What no account's password is, for the tests about a refusal.
pub const WRONG_PASSWORD: &str = "not the password";

/// A password holding the separator RFC 7617 makes the first colon, for the
/// test that the rest of a credential is the password.
pub const COLON_PASSWORD: &str = "pass:with:colons";

/// A person's name as an operator writes it, for the tests about case.
pub const MIXED_CASE_USER: &str = "JaneDoe";

/// One account, as a line of the secret file. Here rather than written at each
/// use, so a test naming its own account adds no credential of its own.
pub fn secret_line(user: &str, password: &str) -> String {
    format!("{user} = \"{password}\"\n")
}

/// The secret as the file holds it, which is what `Accounts::parse` reads.
pub fn developer_secret() -> String {
    format!(
        "{}{}",
        secret_line(DEVELOPER_USER, DEVELOPER_PASSWORD),
        secret_line(OTHER_DEVELOPER_USER, OTHER_DEVELOPER_PASSWORD)
    )
}

/// Those accounts parsed, for a test that authorizes without a file.
pub fn developer_accounts() -> Accounts {
    Accounts::parse(&developer_secret()).expect("the test secret parses")
}

/// The developer half over a credential file under `dir`. Writing that file is
/// `developer_toml`'s job, because only a spawned server reads it.
pub fn developer_config(dir: &Path) -> DeveloperConfig {
    DeveloperConfig {
        password_file: absolute(dir.join("developer-password")),
        list_max_rows: nonzero_u32(100),
    }
}

/// `[developer]` as the file holds it, with the credential file written beside
/// it: a serving process reads it at startup, so a config naming one that is
/// not there never binds.
pub fn developer_toml(dir: &Path) -> String {
    developer_toml_with_rows(dir, developer_config(dir).list_max_rows.get())
}

/// The same section at a listing bound the caller chose, for a test about what
/// a page at the bound says.
pub fn developer_toml_with_rows(dir: &Path, list_max_rows: u32) -> String {
    let DeveloperConfig {
        password_file,
        list_max_rows,
    } = DeveloperConfig {
        list_max_rows: nonzero_u32(list_max_rows),
        ..developer_config(dir)
    };
    std::fs::write(password_file.as_path(), developer_secret()).unwrap();
    format!(
        r#"
[developer]
password_file = "{password_file}"
list_max_rows = {list_max_rows}
"#,
        password_file = password_file.as_path().display(),
    )
}

pub fn absolute(path: impl Into<PathBuf>) -> AbsolutePath {
    AbsolutePath::new(path.into()).expect("a test path is absolute")
}

/// An archive that fails whichever half the caller under test uses, standing
/// in for a bucket that is unreachable.
pub struct FailingArchive {
    pub reason: &'static str,
}

impl Store for FailingArchive {
    fn store(&self, submission: &StoredSubmission<'_>) -> Result<(), ArchiveError> {
        Err(ArchiveError::Io {
            key: submission.object_key(),
            source: std::io::Error::other(self.reason),
        })
    }
}

impl Bytes for FailingArchive {
    fn reader(&self, key: &str) -> Result<ObjectStream, ArchiveError> {
        Err(ArchiveError::Fetch {
            key: key.to_string(),
            reason: self.reason.to_string(),
        })
    }
}

impl List for FailingArchive {
    fn location(&self) -> String {
        "the test archive".to_string()
    }

    fn for_each_key<E: From<ArchiveError>>(
        &self,
        _: impl FnMut(&str) -> Result<(), E>,
    ) -> Result<(), E> {
        Err(ArchiveError::List {
            reason: self.reason.to_string(),
        }
        .into())
    }

    fn page(&self, _: &str, _: &str, _: NonZeroU32) -> Result<Page, ArchiveError> {
        Err(ArchiveError::List {
            reason: self.reason.to_string(),
        })
    }
}

/// One answer an S3 endpoint gave, and the only reader and writer of the
/// cassette format: tests/fixtures/README.md.
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Where scripts/record-s3-fixtures.sh writes and every replay reads.
pub fn cassette() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recordings/s3")
}

impl Reply {
    /// The recorded exchange `<name>.http`, parsed back into the answer it
    /// holds.
    pub fn recorded(name: &str) -> Reply {
        let path = cassette().join(format!("{name}.http"));
        let recording =
            std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let end_of_head = recording
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .unwrap_or_else(|| panic!("{}: no blank line after the headers", path.display()));
        let head = std::str::from_utf8(&recording[..end_of_head])
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let mut lines = head.lines().filter(|line| !line.starts_with('#'));
        let status = lines
            .next()
            .and_then(|line| line.strip_prefix("HTTP/1.1 "))
            .and_then(|status| status.parse().ok())
            .unwrap_or_else(|| panic!("{}: no status line", path.display()));
        Reply {
            status,
            headers: lines
                .map(|line| {
                    let (name, value) = line
                        .split_once(": ")
                        .unwrap_or_else(|| panic!("{}: {line:?} is not a header", path.display()));
                    (name.to_string(), value.to_string())
                })
                .collect(),
            body: recording[end_of_head + 2..].to_vec(),
        }
    }

    /// An answer nothing was recorded for. Only where the assertion is the
    /// status alone, or where the body is one no S3 endpoint produces:
    /// anything an endpoint's own dialect decides is `recorded`.
    pub fn invented(status: u16, body: &str) -> Reply {
        Reply {
            status,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("a listing is text")
    }

    /// Written as `<into>/<name>.http`, with the request that drew it and
    /// where it came from above the answer. It lives here so one place decides
    /// the format both ways; the destination is the caller's, so nothing
    /// overwrites a committed recording without naming the directory it is in.
    pub fn write(
        &self,
        into: &Path,
        name: &str,
        request: &str,
        provenance: &str,
    ) -> std::io::Result<PathBuf> {
        use std::io::Write as _;

        let path = into.join(format!("{name}.http"));
        let mut file = std::fs::File::create(&path)?;
        writeln!(file, "# {request}")?;
        writeln!(file, "# {provenance}")?;
        writeln!(file, "HTTP/1.1 {}", self.status)?;
        for (name, value) in &self.headers {
            writeln!(file, "{name}: {value}")?;
        }
        writeln!(file)?;
        file.write_all(&self.body)?;
        Ok(path)
    }

    /// This answer served over one hop. Framing is that hop's, so the recorded
    /// `Content-Length` is dropped rather than repeated: the body is what was
    /// recorded either way.
    pub fn as_response(&self) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
        let mut response = tiny_http::Response::from_data(self.body.clone())
            .with_status_code(self.status)
            .with_chunked_threshold(usize::MAX);
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("transfer-encoding")
            {
                continue;
            }
            response.add_header(
                tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes())
                    .expect("a recorded header is a header"),
            );
        }
        response
    }
}

/// The keys a recorded listing names, percent-decoded as `encoding-type=url`
/// wrote them. Read straight out of the XML rather than through the archive,
/// so the two readings of one answer are independent.
fn keys_in(reply: &Reply) -> Vec<String> {
    elements(&reply.text(), "Key")
        .iter()
        .map(|key| percent_decoded(key).expect("a recorded key decodes"))
        .collect()
}

/// The keys of a listing that names some: a recording that lost its
/// `<Contents>` would otherwise green an assertion with nothing on either
/// side.
pub fn some_keys_in(reply: &Reply) -> Vec<String> {
    let keys = keys_in(reply);
    assert!(!keys.is_empty(), "the recorded listing names no key");
    keys
}

/// The token a truncated listing hands back to resume from, if it is one.
pub fn token_in(reply: &Reply) -> Option<String> {
    elements(&reply.text(), "NextContinuationToken")
        .first()
        .cloned()
}

fn elements(xml: &str, tag: &str) -> Vec<String> {
    xml.split(&format!("<{tag}>"))
        .skip(1)
        .filter_map(|rest| rest.split_once(&format!("</{tag}>")))
        .map(|(value, _)| value.to_string())
        .collect()
}

/// A listing naming `keys`, in the envelope a real endpoint sent: the recorded
/// answer with its `<Contents>` block repeated once per key. Only the keys are
/// the test's. The namespace, the encoding and the fields around them are the
/// recording's.
pub fn listing_of(keys: &[String]) -> Reply {
    let recorded = Reply::recorded("list-all");
    let listing = recorded.text();
    let opens = listing
        .find("<Contents>")
        .expect("a recorded listing has one");
    let closes = listing
        .rfind("</Contents>")
        .expect("a recorded listing has one")
        + "</Contents>".len();
    let block =
        &listing[opens..listing.find("</Contents>").expect("a closing tag") + "</Contents>".len()];
    let contents: String = keys
        .iter()
        .map(|key| replace_element(block, "Key", &key.replace('/', "%2F")))
        .collect();
    let head = replace_element(&listing[..opens], "KeyCount", &keys.len().to_string());
    Reply {
        body: format!("{head}{contents}{}", &listing[closes..]).into_bytes(),
        ..recorded
    }
}

fn replace_element(xml: &str, tag: &str, value: &str) -> String {
    let (before, rest) = xml
        .split_once(&format!("<{tag}>"))
        .unwrap_or_else(|| panic!("no <{tag}> to replace"));
    let (_, after) = rest
        .split_once(&format!("</{tag}>"))
        .unwrap_or_else(|| panic!("no </{tag}> to replace"));
    format!("{before}<{tag}>{value}</{tag}>{after}")
}

/// The opening two bytes of a TLS record: content type 22 (handshake), then
/// the legacy record version's major byte (RFC 8446 §5.1).
pub const TLS_HANDSHAKE_PREFIX: [u8; 2] = [0x16, 0x03];

/// Whatever one connection to `listener` sends first. Takes more bytes than
/// the caller asserts on so a cleartext regression prints as readable text.
pub fn opening_bytes(listener: std::net::TcpListener, budget: std::time::Duration) -> Vec<u8> {
    use std::io::{ErrorKind, Read};

    listener.set_nonblocking(true).unwrap();
    let start = std::time::Instant::now();
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(start.elapsed() < budget, "nothing connected in {budget:?}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(budget)).unwrap();
    let mut buffer = [0u8; 5];
    let read = stream
        .read(&mut buffer)
        .expect("reading the peer's opening bytes");
    buffer[..read].to_vec()
}
