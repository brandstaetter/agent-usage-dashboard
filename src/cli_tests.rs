use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use clap::Parser;
use tempfile::tempdir;
use uuid::Uuid;

use super::*;
use crate::domain::{Availability, LimitKind, Provider, Quality, WindowKind};
use crate::providers::codex::CodexObservation;
use crate::providers::github_copilot::{CopilotError, CopilotObservation, CopilotPhase};
use crate::providers::vibe::MAX_STATUS_INPUT_BYTES as VIBE_MAX_STATUS_INPUT_BYTES;

#[test]
fn parses_commands_global_data_dir_and_custom_codex_path() {
    let parsed = Cli::try_parse_from([
        "usage",
        "--data-dir",
        "portable",
        "refresh",
        "codex",
        "--executable",
        "tools/codex",
    ])
    .unwrap();
    assert_eq!(parsed.data_dir, Some(PathBuf::from("portable")));
    assert!(matches!(
        parsed.command,
        Some(Command::Refresh {
            provider: RefreshCommand::Codex { executable }
        }) if executable.as_deref() == Some(Path::new("tools/codex"))
    ));

    let help = Cli::try_parse_from(["usage", "--help"]).unwrap_err();
    assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    let ingest = Cli::try_parse_from(["usage", "ingest", "claude"]).unwrap();
    assert!(matches!(
        ingest.command,
        Some(Command::Ingest {
            provider: IngestCommand::Claude
        })
    ));
}

#[test]
fn parses_watch_history_and_validated_alert_settings() {
    let watch = Cli::try_parse_from([
        "usage",
        "--codex-refresh-seconds",
        "30",
        "--low-remaining-percent",
        "12.5",
        "--native-notifications",
        "watch",
        "codex",
    ])
    .unwrap();
    assert!(matches!(
        watch.command,
        Some(Command::Watch {
            provider: WatchCommand::Codex { .. }
        })
    ));
    let config = merged_config(AppConfig::default(), &watch).unwrap();
    assert_eq!(config.codex_refresh_seconds, 30);
    assert_eq!(config.low_remaining_percent, 12.5);
    assert!(config.native_notifications);

    let history = Cli::try_parse_from(["usage", "history", "--limit", "25"]).unwrap();
    assert!(matches!(
        history.command,
        Some(Command::History {
            limit: 25,
            provider: None,
            json: false
        })
    ));
    assert!(Cli::try_parse_from(["usage", "history", "--limit", "0"]).is_err());

    let invalid =
        Cli::try_parse_from(["usage", "--codex-refresh-seconds", "29", "dashboard"]).unwrap();
    assert!(matches!(
        merged_config(AppConfig::default(), &invalid),
        Err(CliError::Config(_))
    ));

    let watch_help = Cli::try_parse_from(["usage", "watch", "codex", "--help"])
        .unwrap_err()
        .to_string();
    assert!(watch_help.contains("Continuously poll Codex app-server"));
    assert!(!watch_help.contains("once and persist"));
}

#[test]
fn config_persistence_cli_applies_only_explicit_overrides() {
    let cli = Cli::try_parse_from([
        "usage",
        "--config-file",
        "portable.toml",
        "--codex-refresh-seconds",
        "120",
        "--no-native-notifications",
        "config",
        "show",
    ])
    .unwrap();
    let persisted = AppConfig {
        codex_refresh_seconds: 60,
        copilot_refresh_seconds: 300,
        claude_stale_after_seconds: 2_400,
        antigravity_stale_after_seconds: 3_000,
        vibe_refresh_seconds: 300,
        vibe_stale_after_seconds: 3_600,
        vibe_context_window: 262_144,
        retention_days: 90,
        low_remaining_percent: 7.5,
        reset_soon_seconds: 180,
        native_notifications: true,
        provider_preferences: Default::default(),
    };
    let merged = merged_config(persisted.clone(), &cli).unwrap();
    assert_eq!(merged.codex_refresh_seconds, 120);
    assert!(!merged.native_notifications);
    assert_eq!(merged.claude_stale_after_seconds, 2_400);
    assert_eq!(merged.antigravity_stale_after_seconds, 3_000);
    assert_eq!(merged.retention_days, 90);
    assert_eq!(merged.low_remaining_percent, 7.5);
    assert_eq!(merged.reset_soon_seconds, 180);
    assert_eq!(cli.config_file, Some(PathBuf::from("portable.toml")));
    assert!(matches!(
        cli.command,
        Some(Command::Config {
            action: ConfigCommand::Show
        })
    ));

    let no_overrides = Cli::try_parse_from(["usage", "config", "show"]).unwrap();
    assert_eq!(
        merged_config(persisted.clone(), &no_overrides).unwrap(),
        persisted
    );
}

#[test]
fn config_persistence_tui_preferences_do_not_persist_cli_overrides() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("settings.toml");
    let durable = AppConfig {
        codex_refresh_seconds: 60,
        retention_days: 90,
        ..AppConfig::default()
    };
    durable.save(&path).unwrap();

    let cli =
        Cli::try_parse_from(["usage", "--codex-refresh-seconds", "120", "dashboard"]).unwrap();
    let effective = merged_config(AppConfig::load(&path).unwrap(), &cli).unwrap();
    assert_eq!(effective.codex_refresh_seconds, 120);

    let preferences = crate::config::ProviderPreferences {
        order: vec!["claude".into(), "codex".into()],
        hidden: vec!["codex".into()],
    };
    AppConfig::persist_provider_preferences(&path, preferences.clone()).unwrap();

    let reloaded = AppConfig::load(&path).unwrap();
    assert_eq!(reloaded.provider_preferences, preferences);
    assert_eq!(reloaded.codex_refresh_seconds, 60);
    assert_eq!(reloaded.retention_days, 90);
}

#[test]
fn parses_copilot_commands_runtime_polling_and_validated_cadence() {
    let refresh = Cli::try_parse_from([
        "usage",
        "--copilot-refresh-seconds",
        "600",
        "--copilot-runtime",
        "tools/copilot-runtime",
        "--no-copilot-poll",
        "refresh",
        "copilot",
    ])
    .unwrap();
    assert!(matches!(
        refresh.command,
        Some(Command::Refresh {
            provider: RefreshCommand::Copilot
        })
    ));
    assert_eq!(
        refresh.copilot_runtime,
        Some(PathBuf::from("tools/copilot-runtime"))
    );
    assert!(refresh.no_copilot_poll);
    assert_eq!(
        merged_config(AppConfig::default(), &refresh)
            .unwrap()
            .copilot_refresh_seconds,
        600
    );
    let persisted = merged_config(AppConfig::default(), &refresh)
        .unwrap()
        .to_toml()
        .unwrap();
    assert!(!persisted.contains("tools/copilot-runtime"));
    assert!(!persisted.contains("copilot_runtime"));

    let watch = Cli::try_parse_from(["usage", "watch", "copilot"]).unwrap();
    assert!(matches!(
        watch.command,
        Some(Command::Watch {
            provider: WatchCommand::Copilot
        })
    ));
    for invalid in [59, 3_601] {
        let cli = Cli::try_parse_from([
            "usage",
            "--copilot-refresh-seconds",
            &invalid.to_string(),
            "dashboard",
        ])
        .unwrap();
        assert!(matches!(
            merged_config(AppConfig::default(), &cli),
            Err(CliError::Config(_))
        ));
    }
}

#[test]
fn dashboard_polling_cli_has_configurable_executable_and_offline_escape_hatch() {
    let cli = Cli::try_parse_from([
        "usage",
        "--codex-executable",
        "tools/codex-local",
        "--no-codex-poll",
        "dashboard",
    ])
    .unwrap();
    assert_eq!(cli.codex_executable, PathBuf::from("tools/codex-local"));
    assert!(cli.no_codex_poll);
}

#[test]
fn parses_shell_free_claude_relay_trailing_argv() {
    let cli = Cli::try_parse_from([
        "usage",
        "relay",
        "claude",
        "--",
        "npx",
        "-y",
        "ccstatusline@latest",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::Relay {
            provider: RelayCommand::Claude { command }
        }) if command == ["npx", "-y", "ccstatusline@latest"]
    ));
}

#[test]
fn parses_antigravity_ingest_relay_and_stale_override_but_not_polling() {
    let ingest = Cli::try_parse_from([
        "usage",
        "--antigravity-stale-after-seconds",
        "1200",
        "ingest",
        "antigravity",
    ])
    .unwrap();
    assert!(matches!(
        ingest.command,
        Some(Command::Ingest {
            provider: IngestCommand::Antigravity
        })
    ));
    assert_eq!(
        merged_config(AppConfig::default(), &ingest)
            .unwrap()
            .antigravity_stale_after_seconds,
        1_200
    );

    let relay = Cli::try_parse_from([
        "usage",
        "relay",
        "antigravity",
        "--",
        "agy-status",
        "--compact",
    ])
    .unwrap();
    assert!(matches!(
        relay.command,
        Some(Command::Relay {
            provider: RelayCommand::Antigravity { command }
        }) if command == ["agy-status", "--compact"]
    ));

    assert!(Cli::try_parse_from(["usage", "refresh", "antigravity"]).is_err());
    assert!(Cli::try_parse_from(["usage", "watch", "antigravity"]).is_err());
    assert!(Cli::try_parse_from(["usage", "ingest", "gemini"]).is_err());
    assert!(Cli::try_parse_from(["usage", "relay", "gemini", "formatter"]).is_err());
    let refresh_help = Cli::try_parse_from(["usage", "refresh", "--help"])
        .unwrap_err()
        .to_string();
    let watch_help = Cli::try_parse_from(["usage", "watch", "--help"])
        .unwrap_err()
        .to_string();
    assert!(!refresh_help.contains("Query Google Antigravity"));
    assert!(!watch_help.contains("poll Google Antigravity"));
}

#[test]
fn antigravity_stale_override_uses_config_bounds() {
    for invalid in [59_u64, 86_401] {
        let cli = Cli::try_parse_from([
            "usage",
            "--antigravity-stale-after-seconds",
            &invalid.to_string(),
            "dashboard",
        ])
        .unwrap();
        assert!(matches!(
            merged_config(AppConfig::default(), &cli),
            Err(CliError::Config(_))
        ));
    }
}

const ANTIGRAVITY_FIXTURE: &[u8] = br#"{
    "product":"antigravity",
    "version":"1.2.3",
    "private":"do-not-print-or-persist",
    "quota":{
        "pro-model":{"remaining_fraction":0.25,"reset_time":"2026-09-21T00:00:00Z"},
        "invalid-secret-bucket":{"remaining_fraction":2,"private":"do-not-print-or-persist"}
    }
}"#;

#[test]
fn direct_antigravity_ingest_persists_partial_batch_summary_and_success_health() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let observed_at = 1_700_000_000_000;
    let mut output = Vec::new();

    let snapshots = ingest_antigravity(
        &storage,
        ANTIGRAVITY_FIXTURE,
        &mut output,
        observed_at,
        &AppConfig::default(),
    )
    .unwrap();

    assert_eq!(snapshots.len(), 1);
    let rows = storage.latest_snapshots().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].snapshot.as_input().provider,
        Provider::GoogleAntigravity
    );
    assert_eq!(rows[0].snapshot.as_input().scope_key, "pro-model");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Google AI · Antigravity: accepted 1, rejected 1"));
    assert!(!output.contains("pro-model"));
    assert!(!output.contains("invalid-secret-bucket"));
    assert!(!output.contains("do-not-print-or-persist"));
    let database = fs::read(temp.path().join("usage.sqlite3")).unwrap();
    assert!(
        !database
            .windows(b"do-not-print-or-persist".len())
            .any(|window| window == b"do-not-print-or-persist")
    );
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_attempt_at, Some(observed_at));
    assert_eq!(health.last_success_at, Some(observed_at));
    assert_eq!(health.consecutive_failures, 0);
    assert_eq!(health.last_error_class, None);
}

#[test]
fn direct_antigravity_failures_are_sanitized_and_record_approved_classes() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let observed_at = 1_700_000_000_000;
    let sentinel = br#"{"private":"do-not-echo"} trailing"#;

    let parse_error = ingest_antigravity(
        &storage,
        sentinel.as_slice(),
        Vec::new(),
        observed_at,
        &AppConfig::default(),
    )
    .unwrap_err();
    assert!(matches!(
        parse_error,
        CliError::AntigravityIngest { class: "parse" }
    ));
    assert!(!parse_error.to_string().contains("do-not-echo"));
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_error_class.as_deref(), Some("parse"));

    let oversized = vec![b'x'; ANTIGRAVITY_MAX_STATUS_INPUT_BYTES + 1];
    let oversize_error = ingest_antigravity(
        &storage,
        oversized.as_slice(),
        Vec::new(),
        observed_at + 1,
        &AppConfig::default(),
    )
    .unwrap_err();
    assert!(matches!(
        oversize_error,
        CliError::AntigravityIngest { class: "oversize" }
    ));
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_error_class.as_deref(), Some("oversize"));
    assert_eq!(health.consecutive_failures, 2);
}

#[test]
fn empty_antigravity_quota_is_a_successful_zero_window_observation() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let observed_at = 1_700_000_000_000;
    let mut output = Vec::new();

    let rows = ingest_antigravity(
        &storage,
        br#"{"product":"antigravity","quota":null}"#.as_slice(),
        &mut output,
        observed_at,
        &AppConfig::default(),
    )
    .unwrap();

    assert!(rows.is_empty());
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "Google AI · Antigravity: accepted 0, rejected 0\n"
    );
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_success_at, Some(observed_at));
    assert_eq!(health.last_error_class, None);
}

#[test]
fn direct_antigravity_storage_failure_uses_only_the_storage_class() {
    let temp = tempdir().unwrap();
    let database = temp.path().join("usage.sqlite3");
    let storage = Storage::open(&database).unwrap();
    fs::remove_file(&database).unwrap();
    fs::create_dir(&database).unwrap();

    let error = ingest_antigravity(
        &storage,
        ANTIGRAVITY_FIXTURE,
        Vec::new(),
        1_700_000_000_000,
        &AppConfig::default(),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        CliError::AntigravityIngest { class: "storage" }
    ));
    assert_eq!(
        error.to_string(),
        "Google Antigravity ingestion failed: storage"
    );
}

const CLI_RELAY_HELPER_SOURCE: &str = r#"
use std::{env, io::{Read, Write}, process};

fn main() {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    std::io::stdout().write_all(&input).unwrap();
    std::io::stderr().write_all(b"cli-relay-stderr").unwrap();
    let exit_code = env::args().nth(1).unwrap().parse().unwrap();
    process::exit(exit_code);
}
"#;

fn cli_relay_helper() -> &'static PathBuf {
    static HELPER: OnceLock<PathBuf> = OnceLock::new();
    HELPER.get_or_init(|| {
        let directory = tempdir().unwrap().keep();
        let source = directory.join("cli_relay_helper.rs");
        let executable = directory.join(format!("cli-relay-helper{}", env::consts::EXE_SUFFIX));
        fs::write(&source, CLI_RELAY_HELPER_SOURCE).unwrap();
        let compiler = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = ProcessCommand::new(compiler)
            .arg("--edition=2024")
            .arg(&source)
            .arg("-o")
            .arg(&executable)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "CLI relay helper compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        executable
    })
}

#[test]
fn antigravity_relay_preserves_streams_and_records_success() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let config = AppConfig::default();
    let observed_at = 1_700_000_000_000;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let command = [cli_relay_helper().as_os_str().to_owned(), "0".into()];

    let outcome = relay_antigravity(
        Some((&storage, &config)),
        ANTIGRAVITY_FIXTURE,
        &mut stdout,
        &mut stderr,
        &command,
        observed_at,
    )
    .unwrap();

    assert_eq!(outcome.exit_code, 0);
    assert_eq!(stdout, ANTIGRAVITY_FIXTURE);
    assert_eq!(stderr, b"cli-relay-stderr");
    assert_eq!(storage.latest_snapshots().unwrap().len(), 1);
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_success_at, Some(observed_at));
    assert_eq!(health.last_error_class, None);
}

fn relay_cli(data_dir: &Path, config_file: &Path, stale_override: Option<u64>) -> Cli {
    let mut args = vec![
        OsString::from("usage"),
        OsString::from("--data-dir"),
        data_dir.as_os_str().to_owned(),
        OsString::from("--config-file"),
        config_file.as_os_str().to_owned(),
    ];
    if let Some(value) = stale_override {
        args.push(OsString::from("--antigravity-stale-after-seconds"));
        args.push(OsString::from(value.to_string()));
    }
    args.extend([
        OsString::from("relay"),
        OsString::from("antigravity"),
        OsString::from("--"),
        cli_relay_helper().as_os_str().to_owned(),
        OsString::from("0"),
    ]);
    Cli::try_parse_from(args).unwrap()
}

#[test]
fn relay_context_applies_valid_antigravity_stale_override() {
    let temp = tempdir().unwrap();
    let config_file = temp.path().join("settings.toml");
    let cli = relay_cli(temp.path(), &config_file, Some(1_200));

    let (_, config) = relay_context(&cli).expect("valid relay context");

    assert_eq!(config.antigravity_stale_after_seconds, 1_200);
}

#[test]
fn invalid_relay_override_disables_ingestion_without_changing_child_authority() {
    let temp = tempdir().unwrap();
    let cli = relay_cli(temp.path(), &temp.path().join("settings.toml"), Some(59));
    assert!(relay_context(&cli).is_none());

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let command = [cli_relay_helper().as_os_str().to_owned(), "23".into()];
    let outcome = relay_antigravity(
        None,
        ANTIGRAVITY_FIXTURE,
        &mut stdout,
        &mut stderr,
        &command,
        1_700_000_000_000,
    )
    .unwrap();

    assert_eq!(outcome.exit_code, 23);
    assert_eq!(stdout, ANTIGRAVITY_FIXTURE);
    assert_eq!(stderr, b"cli-relay-stderr");
    // Rejected settings disable ingestion but are surfaced as provider
    // health, so the dashboard can explain why no rows arrive.
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    assert!(storage.latest_snapshots().unwrap().is_empty());
    let state = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(state.last_error_class.as_deref(), Some("config"));
    assert_eq!(state.consecutive_failures, 1);
}

#[test]
fn invalid_persisted_relay_config_disables_only_local_ingestion() {
    let temp = tempdir().unwrap();
    let config_file = temp.path().join("settings.toml");
    fs::write(&config_file, "antigravity_stale_after_seconds = 59\n").unwrap();
    let cli = relay_cli(temp.path(), &config_file, None);

    assert!(relay_context(&cli).is_none());

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let command = [cli_relay_helper().as_os_str().to_owned(), "0".into()];
    let outcome = relay_antigravity(
        None,
        ANTIGRAVITY_FIXTURE,
        &mut stdout,
        &mut stderr,
        &command,
        1_700_000_000_000,
    )
    .unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(stdout, ANTIGRAVITY_FIXTURE);
    assert_eq!(stderr, b"cli-relay-stderr");
    // Rejected settings disable ingestion but are surfaced as provider
    // health, so the dashboard can explain why no rows arrive.
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    assert!(storage.latest_snapshots().unwrap().is_empty());
    let state = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(state.last_error_class.as_deref(), Some("config"));
    assert_eq!(state.consecutive_failures, 1);
}

#[test]
fn antigravity_relay_child_failure_is_authoritative_and_health_is_wrapped_command() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let config = AppConfig::default();
    let observed_at = 1_700_000_000_000;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let command = [cli_relay_helper().as_os_str().to_owned(), "23".into()];

    let outcome = relay_antigravity(
        Some((&storage, &config)),
        ANTIGRAVITY_FIXTURE,
        &mut stdout,
        &mut stderr,
        &command,
        observed_at,
    )
    .unwrap();

    assert_eq!(outcome.exit_code, 23);
    assert_eq!(stdout, ANTIGRAVITY_FIXTURE);
    assert_eq!(stderr, b"cli-relay-stderr");
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_error_class.as_deref(), Some("wrapped_command"));
    assert_eq!(health.consecutive_failures, 1);
}

#[test]
fn antigravity_relay_parse_failure_is_silent_and_durable() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let config = AppConfig::default();
    let observed_at = 1_700_000_000_000;
    let input = br#"{"private":"relay-do-not-echo"} trailing"#;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let command = [cli_relay_helper().as_os_str().to_owned(), "0".into()];

    let outcome = relay_antigravity(
        Some((&storage, &config)),
        input.as_slice(),
        &mut stdout,
        &mut stderr,
        &command,
        observed_at,
    )
    .unwrap();

    assert_eq!(outcome.exit_code, 0);
    assert_eq!(stdout, input);
    assert_eq!(stderr, b"cli-relay-stderr");
    assert!(storage.latest_snapshots().unwrap().is_empty());
    let health = storage
        .provider_state(Provider::GoogleAntigravity)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_error_class.as_deref(), Some("parse"));
    assert_eq!(health.consecutive_failures, 1);
}

#[test]
fn relayed_claude_capture_persists_best_effort_without_summary_output() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let input = br#"{"private":"discard","rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1800000000}}}"#;

    ingest_relayed_claude(
        Some((&storage, &AppConfig::default())),
        CapturedInput::Complete(input),
        1_700_000_000_000,
    )
    .unwrap();

    let rows = storage.latest_snapshots().unwrap();
    assert_eq!(rows.len(), 1);
    let row = rows[0].snapshot.as_input();
    assert_eq!(row.provider, Provider::Claude);
    assert_eq!(row.used_percent, 42.5);
    assert!(!format!("{row:?}").contains("discard"));
    assert!(storage.recent_alerts(10).unwrap().is_empty());
}

#[test]
fn relayed_claude_malformed_capture_is_a_sanitized_callback_failure() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();

    let result = ingest_relayed_claude(
        Some((&storage, &AppConfig::default())),
        CapturedInput::Complete(br#"{"private":"do-not-echo"} trailing"#),
        1_700_000_000_000,
    );

    assert_eq!(result, Err(()));
    assert!(storage.latest_snapshots().unwrap().is_empty());
}

#[test]
fn relayed_claude_overflow_and_absent_context_skip_ingestion() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let config = AppConfig::default();

    ingest_relayed_claude(
        Some((&storage, &config)),
        CapturedInput::Overflow,
        1_700_000_000_000,
    )
    .unwrap();
    ingest_relayed_claude(
        None,
        CapturedInput::Complete(b"not-json-and-no-local-context"),
        1_700_000_000_000,
    )
    .unwrap();

    assert!(storage.latest_snapshots().unwrap().is_empty());
}

#[test]
fn data_directory_override_resolves_the_sqlite_path() {
    assert_eq!(
        database_path(Some(Path::new("portable"))).unwrap(),
        PathBuf::from("portable").join("usage.sqlite3")
    );
}

#[test]
fn claude_ingest_round_trips_and_summary_excludes_unrelated_input() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let input = br#"{"session_id":"do-not-print","transcript_path":"private/path","rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1800000000},"seven_day":{"used_percentage":17}}}"#;
    let mut output = Vec::new();

    ingest_claude(&storage, input.as_slice(), &mut output, 1_700_000_000_000).unwrap();

    let rows = storage.latest_snapshots().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].snapshot.as_input().provider, Provider::Claude);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Claude: 5h 42.5% used, 57.5% left"));
    assert!(!output.contains("do-not-print"));
    assert!(!output.contains("private/path"));
    assert!(output.len() < 120);
}

struct FakeProbe;

impl CodexProbe for FakeProbe {
    fn read(&self, observed_at: i64) -> Result<CodexObservation, CodexError> {
        Ok(CodexObservation {
            snapshots: vec![QuotaSnapshotInput {
                provider: Provider::Codex,
                scope_key: "subscription".into(),
                window_kind: WindowKind::Rolling5h,
                limit_kind: LimitKind::Limited,
                window_duration_seconds: Some(18_000),
                used_percent: 25.0,
                resets_at: Some(1_800_000_000),
                observed_at,
                availability: Availability::Allowed,
                source_version: Some("fake".into()),
                quality: Quality::Fresh,
                source_sequence: Uuid::new_v4(),
            }],
            rejected_windows: 0,
        })
    }
}

struct FakeCopilotProbe {
    results: Mutex<VecDeque<Result<CopilotObservation, CopilotError>>>,
}

impl FakeCopilotProbe {
    fn new(results: impl IntoIterator<Item = Result<CopilotObservation, CopilotError>>) -> Self {
        Self {
            results: Mutex::new(results.into_iter().collect()),
        }
    }
}

impl CopilotProbe for FakeCopilotProbe {
    fn read(&self, _observed_at: i64) -> Result<CopilotObservation, CopilotError> {
        self.results.lock().unwrap().pop_front().unwrap()
    }
}

fn copilot_row(scope_key: &str, limit_kind: LimitKind, used_percent: f64) -> QuotaSnapshotInput {
    QuotaSnapshotInput {
        provider: Provider::GitHubCopilot,
        scope_key: scope_key.into(),
        window_kind: WindowKind::Monthly,
        limit_kind,
        window_duration_seconds: None,
        used_percent,
        resets_at: Some(1_800_000_000),
        observed_at: 1_700_000_000_000,
        availability: Availability::Allowed,
        source_version: Some("fake".into()),
        quality: Quality::Fresh,
        source_sequence: Uuid::new_v4(),
    }
}

#[test]
fn injected_copilot_refresh_persists_finite_and_unlimited_rows_and_health() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let probe = FakeCopilotProbe::new([Ok(CopilotObservation {
        snapshots: vec![
            copilot_row("premium_interactions", LimitKind::Limited, 25.0),
            copilot_row("chat", LimitKind::Unlimited, 0.0),
        ],
        rejected_windows: 0,
    })]);
    let mut output = Vec::new();

    let rows = refresh_copilot(
        &storage,
        &probe,
        &mut output,
        1_700_000_000_000,
        &AppConfig::default(),
        false,
    )
    .unwrap();

    assert_eq!(rows.len(), 2);
    let stored = storage.latest_snapshots().unwrap();
    assert!(stored.iter().any(|row| {
        let row = row.snapshot.as_input();
        row.scope_key == "premium_interactions" && row.limit_kind == LimitKind::Limited
    }));
    assert!(stored.iter().any(|row| {
        let row = row.snapshot.as_input();
        row.scope_key == "chat" && row.limit_kind == LimitKind::Unlimited
    }));
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "GitHub Copilot: Premium interactions 25.0% used, 75.0% left | Chat Unlimited\n"
    );
    let state = storage
        .provider_state(Provider::GitHubCopilot)
        .unwrap()
        .unwrap();
    assert_eq!(state.last_success_at, Some(1_700_000_000_000));
    assert_eq!(state.consecutive_failures, 0);
}

#[test]
fn copilot_empty_success_prints_exact_summary_and_records_success() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let probe = FakeCopilotProbe::new([Ok(CopilotObservation {
        snapshots: Vec::new(),
        rejected_windows: 0,
    })]);
    let mut output = Vec::new();

    refresh_copilot(
        &storage,
        &probe,
        &mut output,
        1_700_000_000_000,
        &AppConfig::default(),
        false,
    )
    .unwrap();

    assert_eq!(
        String::from_utf8(output).unwrap(),
        "GitHub Copilot: no quota windows\n"
    );
    assert!(storage.latest_snapshots().unwrap().is_empty());
    assert_eq!(
        storage
            .provider_state(Provider::GitHubCopilot)
            .unwrap()
            .unwrap()
            .last_success_at,
        Some(1_700_000_000_000)
    );
}

#[test]
fn copilot_failures_store_only_stable_classes_and_leave_other_health_untouched() {
    let errors = [
        CopilotError::Spawn,
        CopilotError::Timeout(CopilotPhase::Rpc),
        CopilotError::NotAuthenticated,
        CopilotError::NotEntitled,
        CopilotError::Protocol,
        CopilotError::Rpc,
    ];
    for error in errors {
        let temp = tempdir().unwrap();
        let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
        storage
            .record_provider_success(Provider::Codex, 1_699_999_999_000)
            .unwrap();
        let codex_before = storage.provider_state(Provider::Codex).unwrap();
        let probe = FakeCopilotProbe::new([Err(error)]);
        let mut output = Vec::new();
        let result = refresh_copilot(
            &storage,
            &probe,
            &mut output,
            1_700_000_000_000,
            &AppConfig::default(),
            false,
        );

        assert!(matches!(
            &result,
            Err(CliError::CopilotRefresh { class }) if *class == error.class()
        ));
        assert!(output.is_empty());
        let state = storage
            .provider_state(Provider::GitHubCopilot)
            .unwrap()
            .unwrap();
        assert_eq!(state.last_error_class.as_deref(), Some(error.class()));
        assert_eq!(
            storage.provider_state(Provider::Codex).unwrap(),
            codex_before
        );
        let message = result.unwrap_err().to_string();
        assert_eq!(
            message,
            format!("GitHub Copilot refresh failed: {}", error.class())
        );
        assert!(!message.contains("private"));
        assert!(!message.contains("runtime"));
    }
}

#[test]
fn copilot_watch_uses_configured_cadence_and_stops_cleanly_with_fake_probe() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let probe = FakeCopilotProbe::new([Ok(CopilotObservation {
        snapshots: Vec::new(),
        rejected_windows: 0,
    })]);
    let config = AppConfig {
        copilot_refresh_seconds: 600,
        ..AppConfig::default()
    };
    let running = AtomicBool::new(true);
    let mut waited = None;
    let mut output = Vec::new();

    watch::run_copilot_loop(
        &storage,
        &probe,
        &config,
        &running,
        &mut output,
        || Ok(1_700_000_000_000),
        |signal, duration| {
            waited = Some(duration);
            signal.store(false, Ordering::SeqCst);
        },
        false,
    )
    .unwrap();

    assert_eq!(waited, Some(Duration::from_secs(600)));
    let output = String::from_utf8(output).unwrap();
    assert!(output.starts_with("Watching GitHub Copilot every 600 seconds"));
    assert!(output.contains("GitHub Copilot: no quota windows"));
    assert!(output.ends_with("GitHub Copilot watch stopped.\n"));
    assert!(!running.load(Ordering::SeqCst));
}

#[test]
fn injected_codex_probe_persists_without_an_authenticated_account() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let mut output = Vec::new();

    refresh_codex(&storage, &FakeProbe, &mut output, 1_700_000_000_000).unwrap();

    assert_eq!(storage.latest_snapshots().unwrap().len(), 1);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "Codex: 5h 25.0% used, 75.0% left\n"
    );
}

#[test]
fn ingest_rejects_more_than_one_json_value() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let error = ingest_claude(
        &storage,
        br#"{"rate_limits":{}} {"second":true}"#.as_slice(),
        Vec::new(),
        1_700_000_000_000,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        CliError::Claude(ClaudeParseError::InvalidDocument)
    ));
}

#[test]
fn successful_claude_ingest_evaluates_alerts_and_history_without_raw_input() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let reset = 1_800_000_000;
    let prior = QuotaSnapshot::new(QuotaSnapshotInput {
        provider: Provider::Claude,
        scope_key: "subscription".into(),
        window_kind: WindowKind::Rolling5h,
        limit_kind: LimitKind::Limited,
        window_duration_seconds: Some(18_000),
        used_percent: 70.0,
        resets_at: Some(reset),
        observed_at: 1_700_000_000_000 - 1,
        availability: Availability::Unknown,
        source_version: None,
        quality: Quality::Fresh,
        source_sequence: Uuid::new_v4(),
    })
    .unwrap();
    storage.insert_snapshots(&[prior]).unwrap();
    let input = format!(
        r#"{{"private":"discard","rate_limits":{{"five_hour":{{"used_percentage":80,"resets_at":{reset}}}}}}}"#
    );
    let mut output = Vec::new();
    let now = 1_700_000_000_000;
    let rows = ingest_claude(&storage, input.as_bytes(), &mut output, now).unwrap();
    finish_observation(
        &storage,
        &rows,
        &AppConfig::default(),
        now,
        &mut output,
        false,
    )
    .unwrap();
    assert_eq!(storage.recent_alerts(10).unwrap().len(), 1);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("ALERT:"));
    assert!(!output.contains("private"));

    let mut history_output = Vec::new();
    history::write(&storage, &mut history_output, 10, now).unwrap();
    let history_output = String::from_utf8(history_output).unwrap();
    assert!(history_output.contains("kind=low_remaining"));
    assert!(history_output.contains("observed=0s ago"));
    assert!(history_output.contains("reset=in 1157d 9h"));
    assert!(history_output.contains("fired=0s ago"));
    assert!(!history_output.contains("cycle="));
    assert!(!history_output.contains(&now.to_string()));
    assert!(!history_output.contains(&reset.to_string()));
    assert!(!history_output.contains("discard"));
}

#[test]
fn direct_vibe_ingest_persists_usage_and_success_health() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let observed_at = 1_700_000_000_000;
    let mut output = Vec::new();
    let payload = br#"{
        "hook_event_name": "post_llm",
        "session_id": "do-not-persist-session",
        "transcript_path": "do-not-persist-transcript",
        "model": "mistral-medium-3-5",
        "response_text": "do-not-persist-response",
        "usage": {"input_tokens": 1000, "output_tokens": 250, "total_tokens": 1250}
    }"#;

    let snapshots = ingest_vibe(
        &storage,
        payload.as_slice(),
        &mut output,
        observed_at,
        &AppConfig::default(),
    )
    .unwrap();

    assert_eq!(snapshots.len(), 1);
    let rows = storage.latest_snapshots().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].snapshot.as_input().provider, Provider::MistralVibe);
    assert_eq!(rows[0].snapshot.as_input().scope_key, "mistral-medium-3-5");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Mistral Vibe: accepted 1, rejected 0"));
    assert!(!output.contains("do-not-persist"));
    let database = fs::read(temp.path().join("usage.sqlite3")).unwrap();
    for secret in [
        "do-not-persist-session",
        "do-not-persist-transcript",
        "do-not-persist-response",
    ] {
        assert!(
            !database
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()),
            "database must not contain {secret}"
        );
    }
    let health = storage
        .provider_state(Provider::MistralVibe)
        .unwrap()
        .unwrap();
    assert_eq!(health.last_attempt_at, Some(observed_at));
    assert_eq!(health.last_success_at, Some(observed_at));
    assert_eq!(health.consecutive_failures, 0);
}

#[test]
fn direct_vibe_failures_are_sanitized_and_record_approved_classes() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let observed_at = 1_700_000_000_000;

    let sentinel = br#"{"private":"do-not-echo"} trailing"#;
    let parse_error = ingest_vibe(
        &storage,
        sentinel.as_slice(),
        Vec::new(),
        observed_at,
        &AppConfig::default(),
    )
    .unwrap_err();
    assert!(matches!(
        parse_error,
        CliError::VibeIngest { class: "parse" }
    ));
    assert!(!parse_error.to_string().contains("do-not-echo"));

    let oversized = vec![b'x'; VIBE_MAX_STATUS_INPUT_BYTES + 1];
    let oversize_error = ingest_vibe(
        &storage,
        oversized.as_slice(),
        Vec::new(),
        observed_at + 1,
        &AppConfig::default(),
    )
    .unwrap_err();
    assert!(matches!(
        oversize_error,
        CliError::VibeIngest { class: "oversize" }
    ));

    let wrong_window = AppConfig {
        vibe_context_window: 1,
        ..AppConfig::default()
    };
    let window_error = ingest_vibe(
        &storage,
        br#"{"hook_event_name": "post_llm", "usage": {"total_tokens": 1}}"#.as_slice(),
        Vec::new(),
        observed_at + 2,
        &wrong_window,
    )
    .unwrap_err();
    assert!(matches!(
        window_error,
        CliError::VibeIngest { class: "parse" }
    ));

    let health = storage
        .provider_state(Provider::MistralVibe)
        .unwrap()
        .unwrap();
    assert_eq!(health.consecutive_failures, 3);
    assert_eq!(health.last_error_class.as_deref(), Some("parse"));
}

struct FakeVibeBudget(Option<Result<VibeAccountObservation, VibeAccountError>>);

impl VibeBudgetProbe for std::cell::RefCell<FakeVibeBudget> {
    fn read(&self, _observed_at: i64) -> Result<VibeAccountObservation, VibeAccountError> {
        self.borrow_mut()
            .0
            .take()
            .unwrap_or(Err(VibeAccountError::Unavailable))
    }
}

#[test]
fn vibe_refresh_cli_parses_and_validates_its_settings() {
    let parsed = Cli::try_parse_from([
        "usage",
        "--vibe-app-server",
        "custom-vibe-app-server",
        "--vibe-refresh-seconds",
        "600",
        "--no-vibe-poll",
        "refresh",
        "vibe",
    ])
    .unwrap();
    assert_eq!(
        parsed.vibe_app_server.as_deref(),
        Some(std::path::Path::new("custom-vibe-app-server"))
    );
    assert!(parsed.no_vibe_poll);
    assert!(matches!(
        parsed.command,
        Some(Command::Refresh {
            provider: RefreshCommand::Vibe
        })
    ));
    assert_eq!(
        merged_config(AppConfig::default(), &parsed)
            .unwrap()
            .vibe_refresh_seconds,
        600
    );
    let invalid =
        Cli::try_parse_from(["usage", "--vibe-refresh-seconds", "59", "dashboard"]).unwrap();
    assert!(matches!(
        merged_config(AppConfig::default(), &invalid),
        Err(CliError::Config(_))
    ));
}

#[test]
fn vibe_refresh_persists_budget_and_sanitizes_failures() {
    let temp = tempfile::tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let row = QuotaSnapshotInput {
        provider: Provider::MistralVibe,
        scope_key: "vibe_code".into(),
        window_kind: WindowKind::Monthly,
        limit_kind: LimitKind::Limited,
        window_duration_seconds: None,
        used_percent: 42.0,
        resets_at: Some(1_796_083_200),
        observed_at: 1_700_000_000_000,
        availability: Availability::Allowed,
        source_version: None,
        quality: Quality::Fresh,
        source_sequence: uuid::Uuid::new_v4(),
    };
    let probe = std::cell::RefCell::new(FakeVibeBudget(Some(Ok(VibeAccountObservation {
        snapshots: vec![row],
    }))));
    let mut output = Vec::new();
    let accepted = refresh_vibe(
        &storage,
        &probe,
        &mut output,
        1_700_000_000_000,
        &AppConfig::default(),
        false,
    )
    .unwrap();
    assert_eq!(accepted.len(), 1);
    assert!(String::from_utf8(output).unwrap().contains("Mistral Vibe"));
    let state = storage
        .provider_state(Provider::MistralVibe)
        .unwrap()
        .unwrap();
    assert_eq!(state.last_success_at, Some(1_700_000_000_000));

    let error = refresh_vibe(
        &storage,
        &probe,
        Vec::new(),
        1_700_000_001_000,
        &AppConfig::default(),
        false,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Mistral Vibe refresh failed: unavailable"
    );
    let state = storage
        .provider_state(Provider::MistralVibe)
        .unwrap()
        .unwrap();
    assert_eq!(state.consecutive_failures, 1);
    assert_eq!(state.last_error_class.as_deref(), Some("unavailable"));
}

#[test]
fn codex_subcommands_defer_to_the_global_executable_unless_overridden() {
    for subcommand in ["refresh", "watch"] {
        let cli = Cli::try_parse_from([
            "usage",
            "--codex-executable",
            "tools/codex-global",
            subcommand,
            "codex",
        ])
        .unwrap();
        assert_eq!(cli.codex_executable, PathBuf::from("tools/codex-global"));
        let specific = match cli.command {
            Some(Command::Refresh {
                provider: RefreshCommand::Codex { executable },
            })
            | Some(Command::Watch {
                provider: WatchCommand::Codex { executable },
            }) => executable,
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(specific, None);
    }
}

#[test]
fn malformed_config_names_the_position_and_key_without_echoing_values() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let mut source = AppConfig::default().to_toml().unwrap();
    source.insert_str(0, "provider_token = 'secret'\n");
    fs::write(&path, &source).unwrap();
    let error = AppConfig::load(&path).unwrap_err().to_string();
    assert!(error.contains("line 1, column 1"), "{error}");
    assert!(error.contains("unknown field `provider_token`"), "{error}");
    assert!(!error.contains("secret"));

    fs::write(&path, "codex_refresh_seconds = 'hunter2'\n").unwrap();
    let error = AppConfig::load(&path).unwrap_err().to_string();
    assert!(error.contains("line 1"), "{error}");
    assert!(error.contains("invalid syntax or value"), "{error}");
    assert!(!error.contains("hunter2"));
}

#[test]
fn config_path_and_reset_work_while_the_config_file_is_malformed() {
    let temp = tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    fs::write(&config_path, "not = [valid").unwrap();
    let paths = AppPaths::resolve_with_config(Some(temp.path()), Some(&config_path)).unwrap();

    let mut output = Vec::new();
    write_config_paths(&paths, &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains(&format!("config file: {}", config_path.display())));
    assert!(output.contains("usage.sqlite3"));

    let mut output = Vec::new();
    reset_config(&config_path, &mut output).unwrap();
    assert_eq!(AppConfig::load(&config_path).unwrap(), AppConfig::default());
    let backup = temp.path().join("config.toml.bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), "not = [valid");

    // With no existing file, reset simply writes defaults.
    let fresh = temp.path().join("fresh.toml");
    reset_config(&fresh, Vec::new()).unwrap();
    assert_eq!(AppConfig::load(&fresh).unwrap(), AppConfig::default());
    assert!(!temp.path().join("fresh.toml.bak").exists());
}

#[test]
fn claude_ingestion_records_health_for_success_and_each_failure_class() {
    let temp = tempdir().unwrap();
    let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
    let state = |storage: &Storage| storage.provider_state(Provider::Claude).unwrap().unwrap();

    assert!(
        ingest_claude(
            &storage,
            b"not json".as_slice(),
            Vec::new(),
            1_700_000_001_000
        )
        .is_err()
    );
    assert_eq!(state(&storage).last_error_class.as_deref(), Some("parse"));
    assert_eq!(state(&storage).consecutive_failures, 1);

    let oversized = vec![b' '; CLAUDE_MAX_STATUS_INPUT_BYTES + 1];
    assert!(
        ingest_claude(
            &storage,
            oversized.as_slice(),
            Vec::new(),
            1_700_000_002_000
        )
        .is_err()
    );
    assert_eq!(
        state(&storage).last_error_class.as_deref(),
        Some("oversize")
    );
    assert_eq!(state(&storage).consecutive_failures, 2);

    ingest_claude(&storage, b"{}".as_slice(), Vec::new(), 1_700_000_003_000).unwrap();
    assert_eq!(state(&storage).consecutive_failures, 0);
    assert_eq!(state(&storage).last_success_at, Some(1_700_000_003_000));
    assert_eq!(state(&storage).last_error_class, None);

    let config = AppConfig::default();
    assert!(
        ingest_relayed_claude(
            Some((&storage, &config)),
            CapturedInput::Complete(b"[]"),
            1_700_000_004_000
        )
        .is_err()
    );
    assert_eq!(state(&storage).last_error_class.as_deref(), Some("parse"));
    ingest_relayed_claude(
        Some((&storage, &config)),
        CapturedInput::Overflow,
        1_700_000_005_000,
    )
    .unwrap();
    assert_eq!(
        state(&storage).last_error_class.as_deref(),
        Some("oversize")
    );
    ingest_relayed_claude(
        Some((&storage, &config)),
        CapturedInput::Complete(b"{}"),
        1_700_000_006_000,
    )
    .unwrap();
    assert_eq!(state(&storage).last_success_at, Some(1_700_000_006_000));
}

fn status_fixture() -> (tempfile::TempDir, Storage, i64) {
    let directory = tempdir().unwrap();
    let storage = Storage::open(directory.path().join("usage.sqlite3")).unwrap();
    let now = 1_700_000_000_000;
    let input = format!(
        r#"{{"rate_limits":{{"five_hour":{{"used_percentage":42,"resets_at":{}}}}}}}"#,
        now / 1_000 + 3_600
    );
    ingest_claude(&storage, input.as_bytes(), Vec::new(), now).unwrap();
    storage
        .record_provider_failure(Provider::Codex, now, "spawn")
        .unwrap();
    (directory, storage, now)
}

#[test]
fn status_reports_windows_and_health_as_text_and_json() {
    let (_directory, storage, now) = status_fixture();
    let config = AppConfig::default();
    let mut text = Vec::new();
    status::write_status(&storage, &config, &mut text, now, false).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("42.0% used, 58.0% left"));
    assert!(text.contains("spawn x1"));
    assert!(text.contains("check PATH"));

    let mut json = Vec::new();
    status::write_status(&storage, &config, &mut json, now, true).unwrap();
    let document: serde_json::Value = serde_json::from_slice(&json).unwrap();
    let providers = document["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 5);
    let claude = providers
        .iter()
        .find(|entry| entry["provider"] == "claude")
        .unwrap();
    assert_eq!(claude["windows"][0]["used_percent"], 42.0);
    assert_eq!(claude["windows"][0]["stale"], false);
    let codex = providers
        .iter()
        .find(|entry| entry["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["health"]["last_error_class"], "spawn");
}

#[test]
fn history_filters_by_provider_and_emits_json() {
    let (_directory, storage, now) = status_fixture();
    let mut codex_only = Vec::new();
    history::write_filtered(
        &storage,
        &mut codex_only,
        10,
        now,
        Some(Provider::Codex),
        true,
    )
    .unwrap();
    let document: serde_json::Value = serde_json::from_slice(&codex_only).unwrap();
    assert!(document["snapshots"].as_array().unwrap().is_empty());

    let mut claude_only = Vec::new();
    history::write_filtered(
        &storage,
        &mut claude_only,
        10,
        now,
        Some(Provider::Claude),
        true,
    )
    .unwrap();
    let document: serde_json::Value = serde_json::from_slice(&claude_only).unwrap();
    assert_eq!(document["snapshots"][0]["provider"], "claude");
}

#[test]
fn new_commands_parse() {
    let cli = Cli::try_parse_from([
        "agent-usage-dashboard",
        "history",
        "--provider",
        "copilot",
        "--json",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::History {
            limit: 50,
            provider: Some(Provider::GitHubCopilot),
            json: true
        })
    ));
    assert!(
        Cli::try_parse_from(["agent-usage-dashboard", "history", "--provider", "nope"]).is_err()
    );
    for arguments in [
        vec!["agent-usage-dashboard", "status", "--json"],
        vec!["agent-usage-dashboard", "doctor"],
        vec!["agent-usage-dashboard", "watch", "vibe"],
    ] {
        assert!(Cli::try_parse_from(arguments).is_ok());
    }
}

#[test]
fn doctor_reports_without_creating_files() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let config_file = directory.path().join("config").join("config.toml");
    let cli = Cli::try_parse_from([
        "agent-usage-dashboard",
        "--data-dir",
        data.to_str().unwrap(),
        "--config-file",
        config_file.to_str().unwrap(),
        "--codex-executable",
        "/nonexistent/codex",
        "doctor",
    ])
    .unwrap();
    let paths =
        AppPaths::resolve_with_config(cli.data_dir.as_deref(), cli.config_file.as_deref()).unwrap();
    let mut output = Vec::new();
    status::write_doctor(&cli, &paths, &mut output, 1_700_000_000_000).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("not created; defaults in use"));
    assert!(output.contains("not created yet"));
    assert!(output.contains("/nonexistent/codex does not exist"));
    assert!(output.contains("verify: agent-usage-dashboard refresh codex"));
    assert!(!data.exists());
    assert!(!config_file.parent().unwrap().exists());
}
