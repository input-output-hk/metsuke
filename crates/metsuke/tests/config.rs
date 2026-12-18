//! Agent config tests (ticket metsuke-4zo.5): TOML in, validated `Config`
//! out. Required fields fail loudly when absent; cadence and probe knobs
//! default to the shipped values the example config documents.

use std::path::Path;
use std::time::Duration;

use metsuke::config::{Config, LogConfig, LogSource};
use metsuke::logsource::JournalConfig;
use metsuke_wire::envelope::{AgentId, SubmissionKey};
use metsuke_wire::leios::LeiosSigningKey;

mod support;
use support::{test_pool_id, test_submission_key};

fn journal(log: &LogConfig) -> &JournalConfig {
    match &log.source {
        LogSource::Journald(journal) => journal,
        other => panic!("expected a journald source, got {other:?}"),
    }
}

fn minimal_toml() -> String {
    format!(
        r#"
        pool_id = "{}"
        metrics_url = "http://127.0.0.1:12798/metrics"
        upload_url = "https://metsuke.example.org/v1/submit"
        "#,
        test_pool_id().to_bech32()
    )
}

/// A `[log]` section holding only what has no default: the two paths that
/// describe this host and nothing about which lines to ship.
fn minimal_log_section() -> String {
    "[log]\nsource = \"journald\"\njournal_unit = \"cardano-node\"\njournalctl_path = \"/usr/bin/journalctl\"".to_string()
}

// Defaults per the spec: scrape every 5 minutes, upload every hour,
// SNTP against time.cloudflare.com.
#[test]
fn minimal_config_parses_with_shipped_defaults() {
    let config = Config::from_toml(&minimal_toml()).unwrap();
    assert_eq!(config.pool_id, test_pool_id());
    assert_eq!(
        config.metrics_url.as_str(),
        "http://127.0.0.1:12798/metrics"
    );
    assert_eq!(
        config.upload_url.as_str(),
        "https://metsuke.example.org/v1/submit"
    );
    assert_eq!(config.signing_key, None);
    assert_eq!(config.agent_id, None);
    assert_eq!(config.scrape_interval_secs.get(), 300);
    assert_eq!(config.upload_interval_secs.get(), 3600);
    assert_eq!(config.sntp_servers, vec!["time.cloudflare.com:123"]);
    assert_eq!(config.sntp_timeout_secs, 5);
    assert_eq!(
        config.spool_path,
        std::path::PathBuf::from("/var/lib/metsuke/spool.sqlite")
    );
    assert_eq!(config.spool_max_bytes, 32 * 1024 * 1024);
    assert_eq!(config.spool_busy_timeout_secs, 5);
    assert_eq!(config.upload_batch_max_bytes, 4 * 1024 * 1024);
    assert_eq!(config.scrape_timeout_secs, 5);
    assert_eq!(config.scrape_max_body_bytes, 4 * 1024 * 1024);
    assert_eq!(config.upload_timeout_secs, 60);
    assert_eq!(config.upload_jitter_max_secs, 300);
    assert_eq!(config.upload_backoff_max_secs, 86_400);
    assert_eq!(config.compression_level, 0);
    assert_eq!(config.log, None);
}

// ADR 0010: trace collection is what the systemd-journal grant is for, so an
// agent nobody configured for it holds the privileges ADR 0007 allowed and
// starts no journalctl.
#[test]
fn trace_collection_is_absent_until_it_is_configured() {
    assert_eq!(Config::from_toml(&minimal_toml()).unwrap().log, None);
}

// Only the host's own two paths have no default: everything else about which
// lines to ship is shipped configuration.
#[test]
fn a_log_section_naming_only_the_host_s_paths_takes_the_shipped_defaults() {
    let toml = format!("{}\n{}\n", minimal_toml(), minimal_log_section());
    let log = Config::from_toml(&toml).unwrap().log.unwrap();
    assert_eq!(journal(&log).journal_unit, "cardano-node");
    assert_eq!(
        log.namespace_roots,
        [
            "ChainDB",
            "Forge",
            "Leios",
            "LeiosDB",
            "LeiosFetch",
            "LeiosNotify"
        ]
    );
    assert_eq!(
        log.namespaces,
        [
            "ChainDB.AddBlockEvent.AddedToCurrentChain",
            "ChainDB.AddBlockEvent.SwitchedToAFork",
            "Forge.Loop.AdoptedBlock",
            "Forge.Loop.ForgedBlock",
            "Forge.Loop.ForgedEndorserBlock",
            "Leios.AdaptiveEndorsements.Sample",
            "Leios.Voting",
            "Leios.VoteState.VoteAdded",
            "Leios.VoteState.Certified",
            "Leios.VoteState.QuorumMissed",
            "LeiosDB.Stats",
            "LeiosFetch.Client",
            "LeiosNotify.Remote.Receive.BlockAnnouncement"
        ]
    );
    assert!(log.exclude_namespaces.is_empty());
    assert_eq!(log.log_max_bytes, 256 * 1024 * 1024);
    assert_eq!(log.respawn_backoff_secs, 30);
    assert_eq!(journal(&log).start_grace, Duration::from_secs(1));
}

#[test]
fn inherited_namespaces_keep_the_narrower_prefix_at_segment_boundaries() {
    let block = "LeiosFetch.Client.BlockAcquired";
    let txs = "LeiosFetch.Client.BlockTxsAcquired";
    for (roots, expected) in [
        (vec![block], vec![block]),
        (vec![block, txs], vec![block, txs]),
        (vec![block, "LeiosFetch"], vec!["LeiosFetch.Client"]),
        (vec!["LeiosFetch.Cl", "LeiosFetch.ClientExtra"], vec![]),
    ] {
        let toml = format!(
            "{}\n{}\nnamespace_roots = {roots:?}",
            minimal_toml(),
            minimal_log_section()
        );
        let log = Config::from_toml(&toml).unwrap().log.unwrap();
        assert_eq!(log.namespaces, expected, "roots = {roots:?}");
    }
}

#[test]
fn an_explicit_namespace_above_a_narrow_root_is_still_refused() {
    let toml = format!(
        r#"{}
        [log]
        source = "pipe"
        namespace_roots = ["LeiosFetch.Client.BlockAcquired"]
        namespaces = ["LeiosFetch.Client"]
        "#,
        minimal_toml()
    );
    let log = Config::from_toml(&toml).unwrap().log.unwrap();
    assert!(
        metsuke::logselect::SelectConfig::new(
            &log.namespace_roots,
            log.namespaces,
            log.exclude_namespaces,
        )
        .is_err()
    );
}

#[test]
fn a_legacy_ceiling_keeps_the_upgrade_inside_the_operators_limits() {
    let toml = format!(
        "{}\n{}\nnamespace_roots = [\"Consensus\", \"ChainDB\", \"Forge\"]\n",
        minimal_toml(),
        minimal_log_section()
    );
    for extra in [
        "",
        "namespaces = [\"Consensus.LeiosKernel\", \"Consensus.LeiosPeer\"]",
    ] {
        let log = Config::from_toml(&format!("{toml}{extra}"))
            .unwrap()
            .log
            .unwrap();
        let rules = metsuke::logselect::SelectConfig::new(
            &log.namespace_roots,
            log.namespaces,
            log.exclude_namespaces,
        )
        .unwrap();
        assert!(rules.legacy_leios_only());
        assert_eq!(
            metsuke::logselect::select(&rules, r#"{"ns":"Leios.Voting.Voted"}"#),
            metsuke::logselect::Selection::Skip
        );
    }
}

// Neither path is guessable, so a section missing one has to say which.
#[test]
fn a_log_section_without_one_of_the_host_s_paths_fails_loudly() {
    for missing in ["journal_unit", "journalctl_path"] {
        let section: String = minimal_log_section()
            .lines()
            .filter(|line| !line.starts_with(missing))
            .collect::<Vec<_>>()
            .join("\n");
        let err = Config::from_toml(&format!("{}\n{section}\n", minimal_toml())).unwrap_err();
        assert!(
            err.to_string().contains(missing),
            "error must name the missing field, got: {err}"
        );
    }
}

#[test]
fn an_unknown_log_key_fails_loudly() {
    let toml = format!(
        "{}\n{}\nmin_severities = \"Error\"\n",
        minimal_toml(),
        minimal_log_section()
    );
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains("min_severities"),
        "error must name the unknown field, got: {err}"
    );
}

// The retired severity floor. An operator carrying it over from an earlier
// config is told the key is gone, rather than having it read and ignored while
// selection quietly stops honouring it.
#[test]
fn the_retired_min_severity_key_fails_loudly() {
    let toml = format!(
        "{}\n{}\nmin_severity = \"Warning\"\n",
        minimal_toml(),
        minimal_log_section()
    );
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains("min_severity"),
        "error must name the retired field, got: {err}"
    );
}

// Acceptance: scrape and upload cadences are independent configuration.
// Setting one leaves the other at its default.
#[test]
fn scrape_and_upload_cadences_are_independent() {
    let toml = format!("{}\nscrape_interval_secs = 60\n", minimal_toml());
    let config = Config::from_toml(&toml).unwrap();
    assert_eq!(config.scrape_interval_secs.get(), 60);
    assert_eq!(config.upload_interval_secs.get(), 3600);
}

// Acceptance: a zero cadence is refused at parse, naming the field. Accepting
// it would spin the loop with no interval to wait out.
#[test]
fn zero_cadences_are_refused() {
    for field in ["scrape_interval_secs", "upload_interval_secs"] {
        let toml = format!("{}\n{field} = 0\n", minimal_toml());
        let err = Config::from_toml(&toml).unwrap_err();
        assert!(
            err.to_string().contains(field),
            "error must name {field}, got: {err}"
        );
    }
}

const EXAMPLE: &str = include_str!("../../../contrib/config.example.toml");

/// Where the example's optional `[log]` section starts. Everything after it
/// belongs to that table once uncommented, so a test about the top-level
/// defaults has to stop here.
const LOG_SECTION: &str = "# [log]";

/// The example as it reads with every documented value in force: `# key =
/// value` and `# [table]` lines lose their comment, prose keeps it.
fn uncomment(example: &str) -> String {
    example
        .lines()
        .map(|line| {
            line.strip_prefix("# ")
                .filter(|rest| {
                    rest.starts_with('[')
                        || rest.split_once(" = ").is_some_and(|(key, _)| {
                            !key.is_empty()
                                && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                        })
                })
                .unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace("pool1CHANGEME", &test_pool_id().to_bech32())
        // Neither of these documents a default: signing_key shows how the flag
        // and the config interact, agent_id what a set value looks like where
        // the default is the hostname.
        .replace("signing_key = ", "# signing_key = ")
        .replace("agent_id = ", "# agent_id = ")
}

// The example config's commented defaults must be the code's defaults:
// uncommenting every `# key = value` line must parse and change nothing
// (required fields aside, which the example marks with CHANGEME).
#[test]
fn example_config_documents_the_real_defaults() {
    let (before_log, _) = EXAMPLE
        .split_once(LOG_SECTION)
        .expect("the example documents the optional [log] section");
    let all_defaults = Config::from_toml(&uncomment(before_log)).unwrap();
    let minimal = Config::from_toml(&minimal_toml()).unwrap();
    assert_eq!(
        all_defaults,
        Config {
            metrics_url: all_defaults.metrics_url.clone(),
            upload_url: all_defaults.upload_url.clone(),
            ..minimal
        }
    );
}

// The same for the optional section, which the test above has to stop short
// of: its values are the shipped ones, and only the two host paths are choices.
#[test]
fn the_example_log_section_documents_the_real_defaults() {
    let documented = Config::from_toml(&uncomment(EXAMPLE))
        .unwrap()
        .log
        .expect("the example documents a [log] section");
    let shipped = Config::from_toml(&format!(
        "{}\n[log]\nsource = \"journald\"\njournal_unit = \"{}\"\njournalctl_path = \"{}\"\n",
        minimal_toml(),
        journal(&documented).journal_unit,
        journal(&documented).journalctl_path.display(),
    ))
    .unwrap()
    .log
    .unwrap();
    assert_eq!(documented, shipped);
}

/// The startup dump is hand-built, so nothing but this stops a new setting
/// being added and never appearing in the line an operator pastes. The example
/// is the anchor because it already has to document every key, and the two
/// resolved values are asserted by their resolved form: `agent_id` as the name
/// handed in rather than the config's, `signing_key` as the path the flag won.
#[test]
fn the_startup_dump_names_every_setting_the_example_documents() {
    let config = Config::from_toml(&uncomment(EXAMPLE)).unwrap();
    let agent_id = AgentId::parse("relay-1").expect("a fixed name is a slug");
    let dump = config.resolved(
        &agent_id,
        Some(Path::new("/run/credentials/signing-key")),
        &test_submission_key(),
    );

    let mut checked = 0;
    for key in uncomment(EXAMPLE)
        .lines()
        .filter_map(|line| line.split_once(" = "))
        .map(|(key, _)| key.trim())
        .filter(|key| !key.is_empty() && !key.starts_with('#'))
    {
        assert!(
            dump.contains(&format!("\"{key}\"")),
            "the example documents {key}, which the startup dump never names: {dump}"
        );
        checked += 1;
    }
    // A literal, because a loop over nothing passes every assertion in it and
    // would report that the dump names every key while naming none.
    assert!(
        checked > 15,
        "only {checked} keys were read out of the example, so this proves nothing"
    );
    // The two the file cannot tell you, which is the reason the dump is built
    // rather than derived.
    assert!(dump.contains("\"agent_id\":\"relay-1\""), "{dump}");
    assert!(
        dump.contains("\"signing_key\":\"/run/credentials/signing-key\""),
        "{dump}"
    );
}

/// The configs an operator copies, one per log source. `config.example.toml` is
/// the annotated reference and documents every default; these hold only what
/// has to be set, so what is asserted here is that "only" is true.
const MINIMAL: &str = include_str!("../../../contrib/config.minimal.toml");
const PIPE: &str = include_str!("../../../contrib/config.pipe.toml");
const JOURNALD: &str = include_str!("../../../contrib/config.journald.toml");

/// A shipped config with the one value it cannot ship a usable form of.
fn as_shipped(config: &str) -> String {
    assert!(
        config.contains("pool1CHANGEME"),
        "a shipped config marks the pool id for an operator to replace"
    );
    config.replace("pool1CHANGEME", &test_pool_id().to_bech32())
}

// Each shipped config is the minimal one plus its source and nothing else: a
// value that drifted from the code's default would show up here as a config
// that no longer matches the three keys it claims to be.
#[test]
fn every_shipped_config_is_the_minimal_one_plus_its_source() {
    let minimal = Config::from_toml(&minimal_toml()).unwrap();
    assert_eq!(Config::from_toml(&as_shipped(MINIMAL)).unwrap(), minimal);
    for shipped in [PIPE, JOURNALD] {
        let config = Config::from_toml(&as_shipped(shipped)).unwrap();
        assert!(config.log.is_some(), "a source config configures one");
        assert_eq!(
            Config {
                log: None,
                ..config
            },
            minimal
        );
    }
}

#[test]
fn the_shipped_pipe_config_takes_lines_on_stdin() {
    let log = Config::from_toml(&as_shipped(PIPE)).unwrap().log.unwrap();
    assert!(matches!(log.source, LogSource::Pipe(_)), "{:?}", log.source);
}

#[test]
fn the_shipped_journald_config_names_this_host_s_paths() {
    let log = Config::from_toml(&as_shipped(JOURNALD))
        .unwrap()
        .log
        .unwrap();
    assert_eq!(journal(&log).journal_unit, "cardano-node");
    assert_eq!(
        journal(&log).journalctl_path,
        std::path::PathBuf::from("/usr/bin/journalctl")
    );
}

// The commented spool_path that file carries for a host running an agent per
// pool. A commented line is not parsed, so the test above cannot see it, and
// what it documents is a default an operator is copying: pinned here so the
// two cannot drift apart unnoticed.
#[test]
fn the_journald_config_comments_the_spool_path_default() {
    let default = Config::from_toml(&minimal_toml()).unwrap().spool_path;
    let documented = format!("# spool_path = \"{}\"", default.display());
    assert!(
        JOURNALD.contains(&documented),
        "the journald config should carry {documented}"
    );
}

// Every value is required or an explicit default: a config without a
// required field must fail at startup, not run degraded.
#[test]
fn missing_required_field_fails_loudly() {
    let without_upload_url = minimal_toml()
        .lines()
        .filter(|line| !line.contains("upload_url"))
        .collect::<Vec<_>>()
        .join("\n");
    let err = Config::from_toml(&without_upload_url).unwrap_err();
    assert!(
        err.to_string().contains("upload_url"),
        "error must name the missing field, got: {err}"
    );
}

// Ticket metsuke-4zo.40.
#[test]
fn plaintext_upload_url_fails_loudly() {
    let toml = minimal_toml().replace("https://metsuke", "http://metsuke");
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains("upload_url"),
        "error must name the field, got: {err}"
    );
}

// The loopback exemption (why: `UploadUrlError::Plaintext`) is what the
// integration suite uploads through.
#[test]
fn loopback_plaintext_upload_url_parses() {
    let toml = minimal_toml().replace("https://metsuke.example.org", "http://127.0.0.1:9000");
    let config = Config::from_toml(&toml).unwrap();
    assert_eq!(
        config.upload_url.as_str(),
        "http://127.0.0.1:9000/v1/submit"
    );
}

// Dropping the scheme leaves something the URL parser rejects outright,
// which is a different operator mistake from a scheme the agent refuses.
#[test]
fn schemeless_upload_url_says_it_does_not_parse() {
    let toml = minimal_toml().replace("https://metsuke.example.org", "metsuke.example.org");
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains("does not parse as a URL"),
        "error must say it does not parse, got: {err}"
    );
}

// A path alone parses, so only the absent host makes it unusable: say that
// rather than blame the parser.
#[test]
fn path_only_upload_url_names_the_missing_host() {
    let toml = minimal_toml().replace("https://metsuke.example.org/v1/submit", "/v1/submit");
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("must be an absolute URL with a host"),
        "error must name what it wanted, got: {err}"
    );
}

/// The rule both rejections must name, so neither passes on a `NotAbsolute`
/// that happens to mention the field.
const NOT_LOOPBACK: &str = "metrics_url must be http or https to a loopback address";

// Ticket metsuke-4zo.42; why loopback only: `endpoint::MetricsUrl`.
#[test]
fn off_host_metrics_url_fails_loudly() {
    let toml = minimal_toml().replace("127.0.0.1:12798", "10.0.0.5:12798");
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains(NOT_LOOPBACK),
        "error must name the rule, got: {err}"
    );
}

// `localhost` is a name, not an address (why that matters: `MetricsUrl`).
#[test]
fn metrics_url_naming_localhost_fails_loudly() {
    let toml = minimal_toml().replace("127.0.0.1:12798", "localhost:12798");
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains(NOT_LOOPBACK),
        "error must name the rule, got: {err}"
    );
}

#[test]
fn ipv6_loopback_metrics_url_parses() {
    let toml = minimal_toml().replace("127.0.0.1:12798", "[::1]:12798");
    let config = Config::from_toml(&toml).unwrap();
    assert_eq!(config.metrics_url.as_str(), "http://[::1]:12798/metrics");
}

// A typo'd knob silently falling back to a default would hide operator
// intent; unknown fields reject instead.
#[test]
fn unknown_field_fails_loudly() {
    let toml = format!("{}\nupload_intervall_secs = 60\n", minimal_toml());
    let err = Config::from_toml(&toml).unwrap_err();
    assert!(
        err.to_string().contains("upload_intervall_secs"),
        "error must name the unknown field, got: {err}"
    );
}

/// The two schemes load from the same path and produce a config that reads the
/// same, so the dump has to say which one is signing. What it decides is not
/// cosmetic: a cold key settles the pool by derivation, a Leios key is believed
/// only where the roster lists it (ADR 0011), and an operator who copied the
/// wrong file has no other signal until this server refuses them an upload
/// interval later.
#[test]
fn the_startup_dump_says_which_key_is_signing() {
    let config = Config::from_toml(&uncomment(EXAMPLE)).unwrap();
    let agent_id = AgentId::parse("relay-1").expect("a fixed name is a slug");
    let path = Some(Path::new("/run/credentials/signing-key"));

    let cold = SubmissionKey::ColdKey(support::test_key());
    let leios = SubmissionKey::LeiosKey(
        LeiosSigningKey::from_bytes(&[3u8; 32]).expect("a fixed seed is a scalar"),
    );

    let dumped = |key: &SubmissionKey| config.resolved(&agent_id, path, key);
    assert!(
        dumped(&cold).contains("\"signing_key_scheme\":\"cold\""),
        "got: {}",
        dumped(&cold)
    );
    assert!(
        dumped(&leios).contains("\"signing_key_scheme\":\"leios\""),
        "got: {}",
        dumped(&leios)
    );
    // The same path, so nothing else in the line tells them apart.
    assert_ne!(dumped(&cold), dumped(&leios));

    // The public half is there too, and it is the key's rather than the
    // configured pool's: that is what a reader compares against the roster.
    for key in [&cold, &leios] {
        assert!(
            dumped(key).contains(&format!(
                "\"signing_key_public\":\"{}\"",
                key.public_key_hex()
            )),
            "got: {}",
            dumped(key)
        );
    }
}

/// The address the version nudge sends an operator to. The pages are the
/// server's root, and the submissions go to a path under it, so the one the
/// agent can name is the other's origin. The port is part of it: a loopback
/// deployment reached on 8080 has its pages on 8080 too.
#[test]
fn the_server_a_nudge_names_is_the_upload_urls_own() {
    for (upload, server) in [
        (
            "https://metsuke.example.org/v1/submit",
            "https://metsuke.example.org/",
        ),
        ("http://127.0.0.1:8080/v1/submit", "http://127.0.0.1:8080/"),
    ] {
        let toml = minimal_toml().replace("https://metsuke.example.org/v1/submit", upload);
        let config = Config::from_toml(&toml).expect("the endpoint is allowed");

        assert_eq!(config.upload_url.server(), server);
    }
}
