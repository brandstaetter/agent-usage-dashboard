//! One-shot, read-only reports: `status` (latest windows and provider health)
//! and `doctor` (setup check). Neither starts a provider program or touches
//! the network; both read only the dashboard's own files.

use std::{io::Write, path::Path};

use serde_json::{Value, json};

use super::{Cli, CliError};
use crate::{
    config::{AppConfig, AppPaths},
    domain::{LimitKind, Provider},
    program_path, projection,
    providers::vibe_account::DEFAULT_APP_SERVER,
    storage::{ProviderState, Storage, StoredSnapshot},
    time_format::{format_age_millis, format_duration_seconds, format_snapshot_reset},
};

pub(super) const PROVIDERS: [Provider; 5] = [
    Provider::Codex,
    Provider::Claude,
    Provider::GitHubCopilot,
    Provider::GoogleAntigravity,
    Provider::MistralVibe,
];

/// What to do about a stored provider health class.
pub(super) fn health_hint(class: &str) -> &'static str {
    match class {
        "spawn" => {
            "the provider program was not found or could not start; check PATH or pass its path"
        }
        "timeout" => "the provider CLI did not answer in time; check the network and retry",
        "not_authenticated" => "sign in with the provider's own CLI",
        "not_entitled" => "the account has no quota for this product",
        "rpc" | "protocol" | "transport" => {
            "the provider rejected or broke off the request; sign in again or update its CLI"
        }
        "unavailable" => "Vibe reported no subscription budget for the active model or account",
        "parse" | "oversize" => "a status-line or hook payload was rejected; update the agent",
        "wrapped_command" => "the relayed status-line formatter failed; run it directly",
        "config" => "the settings file was rejected; run `config path`, then fix or `config reset`",
        "storage" => "the database could not be written; check --data-dir",
        _ => "see the troubleshooting section of the README",
    }
}

fn is_stale(config: &AppConfig, stored: &StoredSnapshot, now_millis: i64) -> bool {
    let row = stored.snapshot.as_input();
    let age_millis = now_millis.saturating_sub(row.observed_at).max(0);
    let stale_after = (config.stale_after_seconds(row) as i64).saturating_mul(1_000);
    age_millis > stale_after
        || row
            .resets_at
            .is_some_and(|reset| reset <= now_millis / 1_000)
}

pub(super) fn snapshot_json(stored: &StoredSnapshot) -> Value {
    let row = stored.snapshot.as_input();
    json!({
        "provider": row.provider.as_str(),
        "scope_key": row.scope_key,
        "window_kind": row.window_kind.as_str(),
        "limit_kind": row.limit_kind.as_str(),
        "window_duration_seconds": row.window_duration_seconds,
        "used_percent": row.used_percent,
        "remaining_percent": stored.snapshot.remaining_percent(),
        "resets_at": row.resets_at,
        "observed_at_ms": row.observed_at,
        "availability": row.availability.as_str(),
        "quality": row.quality.as_str(),
    })
}

fn health_json(state: Option<&ProviderState>) -> Value {
    match state {
        Some(state) => json!({
            "last_success_at_ms": state.last_success_at,
            "last_attempt_at_ms": state.last_attempt_at,
            "consecutive_failures": state.consecutive_failures,
            "last_error_class": state.last_error_class,
        }),
        None => Value::Null,
    }
}

fn health_text(state: Option<&ProviderState>, now_millis: i64) -> String {
    match state {
        Some(state) if state.consecutive_failures > 0 => {
            let class = state.last_error_class.as_deref().unwrap_or("failed");
            format!(
                "{class} x{} ({})",
                state.consecutive_failures,
                health_hint(class)
            )
        }
        Some(state) => state.last_success_at.map_or_else(
            || "no successful reading yet".into(),
            |at| format!("ok {}", format_age_millis(at, now_millis)),
        ),
        None => "no health record yet".into(),
    }
}

pub(super) fn write_status(
    storage: &Storage,
    config: &AppConfig,
    mut writer: impl Write,
    now_millis: i64,
    as_json: bool,
) -> Result<(), CliError> {
    let latest = storage.latest_snapshots()?;
    let projected = projection::projections(storage, &latest);
    let mut providers_json = Vec::new();
    for provider in PROVIDERS {
        let state = storage.provider_state(provider)?;
        let windows: Vec<_> = latest
            .iter()
            .filter(|stored| stored.snapshot.as_input().provider == provider)
            .collect();
        if as_json {
            let windows: Vec<_> = windows
                .iter()
                .map(|stored| {
                    let stale = is_stale(config, stored, now_millis);
                    let mut value = snapshot_json(stored);
                    value["stale"] = json!(stale);
                    value["projected_full_at_ms"] = json!(
                        projected
                            .get(&stored.id)
                            .filter(|at| !stale && **at > now_millis)
                    );
                    value
                })
                .collect();
            providers_json.push(json!({
                "provider": provider.as_str(),
                "health": health_json(state.as_ref()),
                "windows": windows,
            }));
            continue;
        }
        writeln!(
            writer,
            "{provider}: {}",
            health_text(state.as_ref(), now_millis)
        )?;
        for stored in windows {
            let row = stored.snapshot.as_input();
            let stale = is_stale(config, stored, now_millis);
            let usage = match row.limit_kind {
                LimitKind::Limited => format!(
                    "{:.1}% used, {:.1}% left",
                    row.used_percent,
                    stored.snapshot.remaining_percent()
                ),
                LimitKind::Unlimited => "Unlimited".into(),
            };
            let reset = format_snapshot_reset(
                row.provider,
                row.window_kind,
                row.resets_at,
                row.observed_at,
                now_millis / 1_000,
            );
            let pace = projected
                .get(&stored.id)
                .filter(|at| !stale && **at > now_millis)
                .map(|at| {
                    format!(
                        " full in ~{}",
                        format_duration_seconds((at - now_millis) / 1_000)
                    )
                })
                .unwrap_or_default();
            writeln!(
                writer,
                "  {} {} usage={usage} reset={reset} observed={}{}{pace}",
                row.window_kind,
                row.scope_key,
                format_age_millis(row.observed_at, now_millis),
                if stale { " stale" } else { "" },
            )?;
        }
    }
    if as_json {
        let document = json!({ "generated_at_ms": now_millis, "providers": providers_json });
        writeln!(writer, "{document:#}")?;
    }
    Ok(())
}

fn program_report(label: &str, requested: &Path) -> String {
    let resolved = program_path::resolve(requested.as_os_str());
    if resolved.is_file() {
        format!("  program: {} ({label})", resolved.display())
    } else if requested.components().count() > 1 {
        format!(
            "  program: {} does not exist ({label})",
            requested.display()
        )
    } else {
        format!(
            "  program: `{}` was not found on PATH ({label})",
            requested.display()
        )
    }
}

/// Reports the setup without changing it: no file is created, no provider
/// program is started. A missing database is reported, not created.
pub(super) fn write_doctor(
    cli: &Cli,
    paths: &AppPaths,
    mut writer: impl Write,
    now_millis: i64,
) -> Result<(), CliError> {
    let config_path = paths.config_path();
    let config = AppConfig::load(&config_path);
    writeln!(
        writer,
        "config file: {} ({})",
        config_path.display(),
        match &config {
            Ok(_) if config_path.exists() => "ok".to_owned(),
            Ok(_) => "not created; defaults in use".to_owned(),
            Err(error) => format!("REJECTED: {error}"),
        }
    )?;
    writeln!(writer, "data directory: {}", paths.data_dir.display())?;
    let database_path = paths.database_path();
    let storage = database_path
        .exists()
        .then(|| Storage::open(&database_path));
    writeln!(
        writer,
        "database: {} ({})",
        database_path.display(),
        match &storage {
            None => "not created yet; run the dashboard or a refresh".to_owned(),
            Some(Ok(storage)) => match storage.latest_snapshots() {
                Ok(latest) => format!("ok, {} current windows", latest.len()),
                Err(_) => "UNREADABLE".to_owned(),
            },
            Some(Err(_)) => "UNREADABLE".to_owned(),
        }
    )?;
    let storage = storage.and_then(Result::ok);
    let config = config.unwrap_or_default();

    for provider in PROVIDERS {
        let (acquisition, program, verify) = match provider {
            Provider::Codex => (
                format!("polled every {}s", config.codex_refresh_seconds),
                Some(program_report("--codex-executable", &cli.codex_executable)),
                "agent-usage-dashboard refresh codex",
            ),
            Provider::GitHubCopilot => (
                format!("polled every {}s", config.copilot_refresh_seconds),
                Some(match &cli.copilot_runtime {
                    Some(path) => program_report("--copilot-runtime", path),
                    None => "  program: bundled Copilot runtime".to_owned(),
                }),
                "agent-usage-dashboard refresh copilot",
            ),
            Provider::MistralVibe => (
                format!(
                    "budget polled every {}s; context rows pushed by the post_llm hook",
                    config.vibe_refresh_seconds
                ),
                Some(program_report(
                    "--vibe-app-server",
                    cli.vibe_app_server
                        .as_deref()
                        .unwrap_or(Path::new(DEFAULT_APP_SERVER)),
                )),
                "agent-usage-dashboard refresh vibe",
            ),
            Provider::Claude => (
                "pushed by the Claude Code status line".to_owned(),
                None,
                "set statusLine to `agent-usage-dashboard ingest claude`, then use Claude Code",
            ),
            Provider::GoogleAntigravity => (
                "pushed by the Antigravity status line".to_owned(),
                None,
                "run `/statusline agent-usage-dashboard ingest antigravity`, then `/usage`",
            ),
        };
        writeln!(writer, "{provider} ({acquisition})")?;
        if let Some(program) = program {
            writeln!(writer, "{program}")?;
        }
        let state = match &storage {
            Some(storage) => storage.provider_state(provider).ok().flatten(),
            None => None,
        };
        writeln!(
            writer,
            "  health: {}",
            health_text(state.as_ref(), now_millis)
        )?;
        if state
            .is_none_or(|state| state.consecutive_failures > 0 || state.last_success_at.is_none())
        {
            writeln!(writer, "  verify: {verify}")?;
        }
    }
    Ok(())
}
