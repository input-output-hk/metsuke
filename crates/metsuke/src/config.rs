//! Agent configuration: the TOML file an SPO edits, validated into `Config`.
//! Required fields (`pool_id`, `metrics_url`, `upload_url`) fail loudly when
//! absent or malformed; every cadence and limit is a config knob with a
//! shipped default (see contrib/config.example.toml).

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::endpoint::{MetricsUrl, UploadUrl};
use crate::logselect::is_under;
use crate::logsource::{JournalConfig, PipeConfig};
use crate::sntp;
use metsuke_wire::envelope::{AgentId, PoolId, SubmissionKey};

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The pool this agent reports for, bech32 `pool1…`. Configured rather
    /// than derived from the key, and checked against it at startup
    /// (`identity::check_pool_id`).
    pub pool_id: PoolId,
    /// What to call this Agent on every line it ships. Absent means its own
    /// hostname, slugified (`identity::agent_id`); a value here is slugified
    /// the same way.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// The node's PrometheusSimple endpoint.
    pub metrics_url: MetricsUrl,
    /// The metsuke-server submission endpoint.
    pub upload_url: UploadUrl,
    /// Path to the signing key; `--signing-key` overrides it.
    #[serde(default)]
    pub signing_key: Option<PathBuf>,
    /// Zero would leave no interval to wait out, and a 429 is retryable rather
    /// than a backoff, so a zero cadence hammers the node or this server
    /// without ever slowing down. The type refuses it.
    #[serde(default = "default_scrape_interval_secs")]
    pub scrape_interval_secs: NonZeroU64,
    #[serde(default = "default_upload_interval_secs")]
    pub upload_interval_secs: NonZeroU64,
    /// How many submissions one upload tick may send. One is not enough for a
    /// trace stream: what a node emits between ticks can be more than a single
    /// submission carries, and the difference accumulates until the spool's cap
    /// drops it.
    #[serde(default = "default_upload_max_submissions")]
    pub upload_max_submissions: NonZeroUsize,
    /// SNTP servers as `host:port`, tried in order.
    #[serde(default = "default_sntp_servers")]
    pub sntp_servers: Vec<String>,
    #[serde(default = "default_sntp_timeout_secs")]
    pub sntp_timeout_secs: u64,
    /// The SQLite spool (ADR 0004). The default lives under the systemd
    /// StateDirectory the shipped units create (nix/agent-module.nix).
    #[serde(default = "default_spool_path")]
    pub spool_path: PathBuf,
    /// Scrape spool size cap (semantics: `spool::SpoolConfig`).
    #[serde(default = "default_spool_max_bytes")]
    pub spool_max_bytes: u64,
    /// How long one spool write waits for the other connection to the file
    /// (semantics: `spool::SpoolConfig`).
    #[serde(default = "default_spool_busy_timeout_secs")]
    pub spool_busy_timeout_secs: u64,
    /// Per-envelope payload ceiling (semantics: `delivery::Delivery`). Nothing
    /// ties it to the server's `[ingest].max_body_bytes`, because the two are
    /// different operators' files.
    #[serde(default = "default_upload_batch_max_bytes")]
    pub upload_batch_max_bytes: u64,
    #[serde(default = "default_scrape_timeout_secs")]
    pub scrape_timeout_secs: u64,
    /// A metrics body larger than this is treated as a failed scrape.
    #[serde(default = "default_scrape_max_body_bytes")]
    pub scrape_max_body_bytes: u64,
    #[serde(default = "default_upload_timeout_secs")]
    pub upload_timeout_secs: u64,
    /// Upper bound on the spread that places this agent within the interval,
    /// and on the spread a retry adds, so agents installed together do not
    /// upload in step (`schedule::Schedule::after`). A ceiling rather than the
    /// spread: one wider than the interval is taken as the interval, so a
    /// cadence shorter than this default keeps it.
    #[serde(default = "default_upload_jitter_max_secs")]
    pub upload_jitter_max_secs: u64,
    /// Clamp on the exponential backoff after 4xx rejections.
    #[serde(default = "default_upload_backoff_max_secs")]
    pub upload_backoff_max_secs: u64,
    /// zstd level for the upload body (meaning: `delivery::Delivery`).
    #[serde(default)]
    pub compression_level: i32,
    /// Trace-line collection. Absent means the agent reads only the metrics
    /// endpoint, holds no journal grant, and behaves exactly as it did before
    /// this section existed (ADR 0010).
    #[serde(default)]
    pub log: Option<LogConfig>,
}

/// Which stream the trace lines come from. Named in the config rather than
/// inferred from stdin: an agent that guessed would collect nothing, or tee
/// nothing, and say neither.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogSourceKind {
    Journald,
    Pipe,
}

/// The configured source with the fields that source needs, and no others.
#[derive(Debug, PartialEq)]
pub enum LogSource {
    Journald(JournalConfig),
    Pipe(PipeConfig),
}

/// The `[log]` section. The unit and the journalctl have no sensible default:
/// which service the node runs as is not something this crate can guess, and
/// neither is where journalctl lives (`logsource::JournalConfig`).
#[derive(Debug, PartialEq, Deserialize)]
#[serde(try_from = "LogToml")]
pub struct LogConfig {
    pub source: LogSource,
    /// The ceiling on every namespace rule this host will ever honour
    /// (semantics: `logselect::SelectConfig::new`).
    pub namespace_roots: Vec<String>,
    /// Namespace prefixes to ship (semantics: `logselect::SelectConfig`).
    pub namespaces: Vec<String>,
    /// Prefixes to drop from the selection. Empty by default.
    pub exclude_namespaces: Vec<String>,
    /// Trace-line spool cap (semantics: `spool::LogSpoolConfig`).
    pub log_max_bytes: u64,
    pub respawn_backoff_secs: u64,
}

/// The `[log]` table as written, before the source's own fields are checked
/// against the source.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogToml {
    source: LogSourceKind,
    journal_unit: Option<String>,
    journalctl_path: Option<PathBuf>,
    /// Zero would confirm nothing, so the type refuses it rather than the
    /// agent starting with the check silently off.
    start_grace_secs: Option<NonZeroU64>,
    pipe_queue_capacity: Option<NonZeroUsize>,
    /// Both sources read lines, so this one is not a source's own field and
    /// neither source refuses it.
    #[serde(default = "default_log_max_line_bytes")]
    max_line_bytes: NonZeroUsize,
    #[serde(default = "default_log_namespace_roots")]
    namespace_roots: Vec<String>,
    namespaces: Option<Vec<String>>,
    #[serde(default)]
    exclude_namespaces: Vec<String>,
    #[serde(default = "default_log_max_bytes")]
    log_max_bytes: u64,
    #[serde(default = "default_log_respawn_backoff_secs")]
    respawn_backoff_secs: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum LogSourceError {
    #[error("[log] source = \"journald\" needs {field}")]
    JournaldNeeds { field: &'static str },
    #[error(
        "[log] source = \"pipe\" reads the node's own stdout and never the journal, \
         so {field} must not be set"
    )]
    PipeRefuses { field: &'static str },
    #[error("[log] source = \"journald\" does not queue lines, so {field} must not be set")]
    JournaldRefuses { field: &'static str },
}

impl TryFrom<LogToml> for LogConfig {
    type Error = LogSourceError;

    fn try_from(toml: LogToml) -> Result<LogConfig, LogSourceError> {
        let source = match toml.source {
            LogSourceKind::Journald => {
                if toml.pipe_queue_capacity.is_some() {
                    return Err(LogSourceError::JournaldRefuses {
                        field: "pipe_queue_capacity",
                    });
                }
                LogSource::Journald(JournalConfig {
                    journal_unit: toml.journal_unit.ok_or(LogSourceError::JournaldNeeds {
                        field: "journal_unit",
                    })?,
                    journalctl_path: toml.journalctl_path.ok_or(LogSourceError::JournaldNeeds {
                        field: "journalctl_path",
                    })?,
                    start_grace: Duration::from_secs(
                        toml.start_grace_secs
                            .unwrap_or_else(default_log_start_grace_secs)
                            .get(),
                    ),
                    max_line_bytes: toml.max_line_bytes,
                })
            }
            LogSourceKind::Pipe => {
                for (field, set) in [
                    ("journal_unit", toml.journal_unit.is_some()),
                    ("journalctl_path", toml.journalctl_path.is_some()),
                    ("start_grace_secs", toml.start_grace_secs.is_some()),
                ] {
                    if set {
                        return Err(LogSourceError::PipeRefuses { field });
                    }
                }
                LogSource::Pipe(PipeConfig {
                    queue_capacity: toml
                        .pipe_queue_capacity
                        .unwrap_or_else(default_pipe_queue_capacity),
                    max_line_bytes: toml.max_line_bytes,
                })
            }
        };
        // SelectConfig::new checks explicit rules against the ceiling as written.
        let namespaces = toml
            .namespaces
            .unwrap_or_else(|| inherited_namespaces(&toml.namespace_roots));
        Ok(LogConfig {
            source,
            namespace_roots: toml.namespace_roots,
            namespaces,
            exclude_namespaces: toml.exclude_namespaces,
            log_max_bytes: toml.log_max_bytes,
            respawn_backoff_secs: toml.respawn_backoff_secs,
        })
    }
}

fn default_scrape_interval_secs() -> NonZeroU64 {
    NonZeroU64::new(300).expect("300 is not zero")
}

fn default_upload_interval_secs() -> NonZeroU64 {
    NonZeroU64::new(3600).expect("3600 is not zero")
}

/// Room for several times what a Leios producer was measured to spool between
/// ticks, so a backlog drains rather than only holding steady. What bounds it
/// is the server's own upload rate limit, which this stays well inside.
fn default_upload_max_submissions() -> NonZeroUsize {
    NonZeroUsize::new(16).expect("16 is not zero")
}

fn default_sntp_servers() -> Vec<String> {
    vec![sntp::DEFAULT_SERVER.to_string()]
}

fn default_sntp_timeout_secs() -> u64 {
    5
}

fn default_spool_path() -> PathBuf {
    PathBuf::from("/var/lib/metsuke/spool.sqlite")
}

fn default_spool_max_bytes() -> u64 {
    32 * 1024 * 1024
}

fn default_spool_busy_timeout_secs() -> u64 {
    5
}

fn default_upload_batch_max_bytes() -> u64 {
    4 * 1024 * 1024
}

/// The node's own trace roots, which is as far as any namespace rule on this
/// host may reach. Wider than the shipped `namespaces` on purpose: the point of
/// a ceiling is to leave room under it while still naming a bound.
fn default_log_namespace_roots() -> Vec<String> {
    vec![
        "ChainDB".to_string(),
        "Forge".to_string(),
        "Leios".to_string(),
        "LeiosDB".to_string(),
        "LeiosFetch".to_string(),
        "LeiosNotify".to_string(),
    ]
}

/// Intersect the defaults with the host's ceiling. A root may cover a whole
/// default prefix or allow only specific branches beneath it.
fn inherited_namespaces(roots: &[String]) -> Vec<String> {
    let mut selected = Vec::new();
    for name in default_log_namespaces() {
        if roots.iter().any(|root| is_under(&name, root)) {
            selected.push(name);
        } else {
            selected.extend(roots.iter().filter(|root| is_under(root, &name)).cloned());
        }
    }
    selected
}

/// What the rewards program asked for, as the namespaces a node actually emits.
/// Which ask each covers, and why this list is the whole selection rule:
/// docs/adr/0010.
fn default_log_namespaces() -> Vec<String> {
    vec![
        "ChainDB.AddBlockEvent.AddedToCurrentChain".to_string(),
        "ChainDB.AddBlockEvent.SwitchedToAFork".to_string(),
        "Forge.Loop.AdoptedBlock".to_string(),
        "Forge.Loop.ForgedBlock".to_string(),
        "Forge.Loop.ForgedEndorserBlock".to_string(),
        "Leios.AdaptiveEndorsements.Sample".to_string(),
        "Leios.Voting".to_string(),
        "Leios.VoteState.VoteAdded".to_string(),
        "Leios.VoteState.Certified".to_string(),
        "Leios.VoteState.QuorumMissed".to_string(),
        "LeiosDB.Stats".to_string(),
        "LeiosFetch.Client".to_string(),
        "LeiosNotify.Remote.Receive.BlockAnnouncement".to_string(),
    ]
}

/// Lines the tee may hold for the spool worker (semantics:
/// `logsource::PipeConfig`).
fn default_pipe_queue_capacity() -> NonZeroUsize {
    NonZeroUsize::new(4096).expect("4096 is not zero")
}

/// 64 KiB leaves headroom above the recorded node output while bounding
/// allocations. In pipe mode the product with
/// `pipe_queue_capacity` is what a queue full of lines at the bound costs.
fn default_log_max_line_bytes() -> NonZeroUsize {
    NonZeroUsize::new(64 * 1024).expect("65536 is not zero")
}

fn default_log_max_bytes() -> u64 {
    256 * 1024 * 1024
}

fn default_log_respawn_backoff_secs() -> u64 {
    30
}

/// A chosen bound, not a measured one: no recording says how long a refused
/// journalctl takes to exit. Paid at every start and respawn (semantics:
/// `logsource::Spawned::confirm_following`).
fn default_log_start_grace_secs() -> NonZeroU64 {
    NonZeroU64::new(1).expect("1 is not zero")
}

fn default_scrape_timeout_secs() -> u64 {
    5
}

fn default_scrape_max_body_bytes() -> u64 {
    4 * 1024 * 1024
}

fn default_upload_timeout_secs() -> u64 {
    60
}

fn default_upload_jitter_max_secs() -> u64 {
    300
}

fn default_upload_backoff_max_secs() -> u64 {
    86_400
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config does not parse: {0}")]
    Toml(#[from] toml::de::Error),
}

/// Which scheme a loaded key is, in CONTEXT.md's words rather than the
/// algorithm's: what an operator needs from this line is whether their pool is
/// settled by the key or looked up in the roster.
fn scheme(key: &SubmissionKey) -> &'static str {
    match key {
        SubmissionKey::ColdKey(_) => "cold",
        SubmissionKey::LeiosKey(_) => "leios",
    }
}

impl Config {
    pub fn from_toml(text: &str) -> Result<Config, ConfigError> {
        Ok(toml::from_str(text)?)
    }

    /// Every setting and the value it resolved to, one JSON line, so an
    /// operator pasting a log hands over their whole configuration with it.
    /// A startup line rather than a flag: the paste that needs it is the one
    /// nobody thought to collect.
    ///
    /// Built by hand rather than derived. `Serialize` on `Config` would print
    /// the file rather than the run, and two fields differ: `agent_id` is
    /// absent from almost every config and resolves to this host's name, and
    /// `signing_key` is absent under systemd because the unit passes the
    /// credential on the command line. Both arrive here already resolved.
    /// `tests/config.rs` holds this to naming every key the example documents.
    pub fn resolved(
        &self,
        agent_id: &AgentId,
        signing_key: Option<&Path>,
        key: &SubmissionKey,
    ) -> String {
        let log = match &self.log {
            None => serde_json::Value::Null,
            Some(log) => {
                let mut fields = serde_json::json!({
                    "namespace_roots": log.namespace_roots,
                    "namespaces": log.namespaces,
                    "exclude_namespaces": log.exclude_namespaces,
                    "log_max_bytes": log.log_max_bytes,
                    "respawn_backoff_secs": log.respawn_backoff_secs,
                });
                let source = match &log.source {
                    LogSource::Journald(journal) => serde_json::json!({
                        "source": "journald",
                        "journal_unit": journal.journal_unit,
                        "journalctl_path": journal.journalctl_path,
                        "start_grace_secs": journal.start_grace.as_secs(),
                        "max_line_bytes": journal.max_line_bytes.get(),
                    }),
                    LogSource::Pipe(pipe) => serde_json::json!({
                        "source": "pipe",
                        "pipe_queue_capacity": pipe.queue_capacity.get(),
                        "max_line_bytes": pipe.max_line_bytes.get(),
                    }),
                };
                let (Some(fields), Some(source)) = (fields.as_object_mut(), source.as_object())
                else {
                    unreachable!("both are object literals");
                };
                fields.extend(source.clone());
                serde_json::Value::Object(fields.clone())
            }
        };
        serde_json::json!({
            "pool_id": self.pool_id.to_string(),
            "agent_id": agent_id.to_string(),
            "metrics_url": self.metrics_url.as_str(),
            "upload_url": self.upload_url.as_str(),
            "signing_key": signing_key,
            // Which scheme was loaded, and the public half of it. Both are
            // public data, and the path alone does not say either: the unit
            // hands the key over as `signing-key` whatever it is, so an
            // operator who copied bls.skey where they meant pool.skey has a
            // config that reads exactly like the one they intended. What
            // actually changed is how their pool is established, from settled
            // by the key to believed against a roster (ADR 0011), and nothing
            // else in this line says so.
            "signing_key_scheme": scheme(key),
            "signing_key_public": key.public_key_hex(),
            "scrape_interval_secs": self.scrape_interval_secs.get(),
            "upload_interval_secs": self.upload_interval_secs.get(),
            "upload_max_submissions": self.upload_max_submissions.get(),
            "sntp_servers": self.sntp_servers,
            "sntp_timeout_secs": self.sntp_timeout_secs,
            "spool_path": self.spool_path,
            "spool_max_bytes": self.spool_max_bytes,
            "spool_busy_timeout_secs": self.spool_busy_timeout_secs,
            "upload_batch_max_bytes": self.upload_batch_max_bytes,
            "scrape_timeout_secs": self.scrape_timeout_secs,
            "scrape_max_body_bytes": self.scrape_max_body_bytes,
            "upload_timeout_secs": self.upload_timeout_secs,
            "upload_jitter_max_secs": self.upload_jitter_max_secs,
            "upload_backoff_max_secs": self.upload_backoff_max_secs,
            "compression_level": self.compression_level,
            "log": log,
        })
        .to_string()
    }
}
