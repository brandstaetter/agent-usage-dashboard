use std::{collections::HashMap, io, path::PathBuf};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap},
};
use thiserror::Error;

use crate::{
    config::{AppConfig, ProviderPreferences},
    dashboard_poll::PollToggles,
    domain::{Availability, LimitKind, Provider},
    storage::{Storage, StoredSnapshot},
    time_format::{format_age_millis, format_duration_seconds, format_snapshot_reset},
};

#[path = "tui_format.rs"]
mod format;
use format::{
    format_usage, format_usage_compact, humanize_scope, paint, provider_label, usage_color,
    window_label,
};

#[path = "tui_runtime.rs"]
mod runtime;

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("terminal operation failed")]
    Terminal(#[from] io::Error),
    #[error("system clock is before the Unix epoch")]
    Clock,
    #[error("provider preferences could not be saved")]
    PreferencesSave,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowView {
    pub provider: Provider,
    pub window: String,
    pub scope: String,
    pub used: String,
    pub used_percent: f64,
    pub limited: bool,
    pub reset: String,
    pub age: String,
    pub state: String,
    pub stale: bool,
}

const PROVIDERS: [Provider; 5] = [
    Provider::Codex,
    Provider::Claude,
    Provider::GitHubCopilot,
    Provider::GoogleAntigravity,
    Provider::MistralVibe,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderEntry {
    pub provider: Provider,
    pub visible: bool,
}

#[derive(Debug)]
pub struct DashboardState {
    pub windows: Vec<WindowView>,
    pub error: Option<String>,
    pub poll_status: String,
    pub recent_alert: Option<String>,
    pub providers: Vec<ProviderEntry>,
    pub selected_provider: usize,
    pub managing_providers: bool,
    pub showing_help: bool,
    /// A sanitized, non-fatal problem shown in the footer until it clears.
    pub notice: Option<String>,
    preferences_changed: bool,
}

impl Default for DashboardState {
    fn default() -> Self {
        Self {
            windows: Vec::new(),
            error: None,
            poll_status: String::new(),
            recent_alert: None,
            providers: PROVIDERS
                .into_iter()
                .map(|provider| ProviderEntry {
                    provider,
                    visible: true,
                })
                .collect(),
            selected_provider: 0,
            managing_providers: false,
            showing_help: false,
            notice: None,
            preferences_changed: false,
        }
    }
}

impl DashboardState {
    pub fn load(
        storage: &Storage,
        config: &AppConfig,
        now_millis: i64,
        polling: PollToggles,
    ) -> Self {
        match storage.latest_snapshots() {
            Ok(snapshots) => {
                let poll_status = poll_status(storage, &snapshots, now_millis, polling);
                let projections = crate::projection::projections(storage, &snapshots);
                Self {
                    windows: project_windows_with(&snapshots, config, now_millis, &projections),
                    error: None,
                    poll_status,
                    recent_alert: recent_alert(storage, now_millis),
                    providers: provider_entries(&config.provider_preferences),
                    ..Self::default()
                }
            }
            Err(_) => Self {
                windows: Vec::new(),
                error: Some(
                    "Latest snapshots are unavailable; the database could not be read.".into(),
                ),
                poll_status: "Provider status unavailable".into(),
                recent_alert: None,
                providers: provider_entries(&config.provider_preferences),
                ..Self::default()
            },
        }
    }

    pub fn provider_preferences(&self) -> ProviderPreferences {
        ProviderPreferences {
            order: self
                .providers
                .iter()
                .map(|entry| entry.provider.as_str().to_owned())
                .collect(),
            hidden: self
                .providers
                .iter()
                .filter(|entry| !entry.visible)
                .map(|entry| entry.provider.as_str().to_owned())
                .collect(),
        }
    }

    pub fn preferences_changed(&self) -> bool {
        self.preferences_changed
    }

    pub fn mark_preferences_saved(&mut self) {
        self.preferences_changed = false;
    }

    fn selected_entry_mut(&mut self) -> Option<&mut ProviderEntry> {
        self.providers.get_mut(self.selected_provider)
    }

    fn move_selected(&mut self, earlier: bool) {
        let Some(selected) = self.providers.get(self.selected_provider) else {
            return;
        };
        if !selected.visible {
            return;
        }
        let adjacent = if earlier {
            (0..self.selected_provider)
                .rev()
                .find(|index| self.providers[*index].visible)
        } else {
            (self.selected_provider + 1..self.providers.len())
                .find(|index| self.providers[*index].visible)
        };
        if let Some(adjacent) = adjacent {
            self.providers.swap(self.selected_provider, adjacent);
            self.selected_provider = adjacent;
            self.preferences_changed = true;
        }
    }
}

fn provider_entries(preferences: &ProviderPreferences) -> Vec<ProviderEntry> {
    preferences
        .reconcile(PROVIDERS.map(Provider::as_str))
        .into_iter()
        .filter_map(|entry| {
            PROVIDERS
                .into_iter()
                .find(|provider| provider.as_str() == entry.key)
                .map(|provider| ProviderEntry {
                    provider,
                    visible: entry.visible,
                })
        })
        .collect()
}

fn poll_status(
    storage: &Storage,
    snapshots: &[StoredSnapshot],
    now_millis: i64,
    polling: PollToggles,
) -> String {
    let codex = provider_poll_status(storage, Provider::Codex, "Codex", now_millis, polling.codex);
    let claude = provider_ingest_status(
        storage,
        Provider::Claude,
        "Claude",
        latest_observed_at(snapshots, Provider::Claude),
        now_millis,
    );
    let copilot = provider_poll_status(
        storage,
        Provider::GitHubCopilot,
        "Copilot",
        now_millis,
        polling.copilot,
    );
    let antigravity = provider_ingest_status(
        storage,
        Provider::GoogleAntigravity,
        "Antigravity",
        latest_observed_at(snapshots, Provider::GoogleAntigravity),
        now_millis,
    );
    if polling.vibe {
        // The subscription budget is polled; hook rows share the same health.
        let vibe = provider_poll_status(storage, Provider::MistralVibe, "Vibe", now_millis, true);
        return format!("Poll: {codex} · {copilot} · {vibe} | Ingest: {claude} · {antigravity}");
    }
    let vibe = provider_ingest_status(
        storage,
        Provider::MistralVibe,
        "Vibe",
        latest_observed_at(snapshots, Provider::MistralVibe),
        now_millis,
    );
    format!("Poll: {codex} · {copilot} | Ingest: {claude} · {antigravity} · {vibe}")
}

fn latest_observed_at(snapshots: &[StoredSnapshot], provider: Provider) -> Option<i64> {
    snapshots
        .iter()
        .filter(|stored| stored.snapshot.as_input().provider == provider)
        .map(|stored| stored.snapshot.as_input().observed_at)
        .max()
}

fn provider_ingest_status(
    storage: &Storage,
    provider: Provider,
    label: &str,
    latest_observed_at: Option<i64>,
    now_millis: i64,
) -> String {
    match storage.provider_state(provider) {
        Ok(Some(state)) if state.consecutive_failures > 0 => format!(
            "{label} {} ×{}",
            sanitized_ingest_error(state.last_error_class.as_deref()),
            state.consecutive_failures
        ),
        Ok(Some(state)) => state.last_success_at.map_or_else(
            || format!("{label} waiting"),
            |at| format!("{label} ok {}", format_age_millis(at, now_millis)),
        ),
        Ok(None) => latest_observed_at.map_or_else(
            || format!("{label} waiting"),
            |at| format!("{label} seen {}", format_age_millis(at, now_millis)),
        ),
        Err(_) => format!("{label} unavailable"),
    }
}

fn sanitized_ingest_error(error_class: Option<&str>) -> &'static str {
    match error_class {
        Some("oversize") => "oversize",
        Some("parse") => "parse",
        Some("storage") => "storage",
        Some("wrapped_command") => "wrapped_command",
        Some("config") => "config",
        _ => "failed",
    }
}

fn provider_poll_status(
    storage: &Storage,
    provider: Provider,
    label: &str,
    now_millis: i64,
    enabled: bool,
) -> String {
    if !enabled {
        return format!("{label} off");
    }
    match storage.provider_state(provider) {
        Ok(Some(state)) if state.consecutive_failures > 0 => format!(
            "{label} {} ×{}",
            state.last_error_class.as_deref().unwrap_or("failed"),
            state.consecutive_failures
        ),
        Ok(Some(state)) => state.last_success_at.map_or_else(
            || format!("{label} starting"),
            |at| format!("{label} ok {}", format_age_millis(at, now_millis)),
        ),
        Ok(None) => format!("{label} starting"),
        Err(_) => format!("{label} unavailable"),
    }
}

fn recent_alert(storage: &Storage, now_millis: i64) -> Option<String> {
    storage
        .recent_alerts(1)
        .ok()?
        .into_iter()
        .next()
        .map(|alert| {
            format!(
                "Latest alert: {} {} {} · {}",
                provider_label(alert.provider),
                window_label(alert.window_kind, None),
                alert.alert_kind,
                format_age_millis(alert.fired_at, now_millis)
            )
        })
}

pub fn project_windows(
    snapshots: &[StoredSnapshot],
    config: &AppConfig,
    now_millis: i64,
) -> Vec<WindowView> {
    project_windows_with(snapshots, config, now_millis, &HashMap::new())
}

/// `projections` maps a snapshot id to the Unix millisecond at which that
/// window is projected to be used up; see [`crate::projection`].
pub fn project_windows_with(
    snapshots: &[StoredSnapshot],
    config: &AppConfig,
    now_millis: i64,
    projections: &HashMap<i64, i64>,
) -> Vec<WindowView> {
    let mut windows: Vec<_> = snapshots
        .iter()
        .map(|stored| {
            let snapshot = &stored.snapshot;
            let row = snapshot.as_input();
            let age_millis = now_millis.saturating_sub(row.observed_at).max(0);
            let age_seconds = age_millis / 1_000;
            let stale_after = config.stale_after_seconds(row) as i64;
            let reset_expired = row
                .resets_at
                .is_some_and(|reset| reset <= now_millis / 1_000);
            let stale = age_millis > stale_after.saturating_mul(1_000) || reset_expired;
            let stale_marker = if stale { " · stale" } else { "" };
            WindowView {
                provider: row.provider,
                window: window_label(row.window_kind, row.window_duration_seconds),
                scope: humanize_scope(&row.scope_key),
                used: match row.limit_kind {
                    LimitKind::Limited => format_usage(row.used_percent),
                    LimitKind::Unlimited => "Unlimited".into(),
                },
                used_percent: row.used_percent,
                limited: row.limit_kind == LimitKind::Limited,
                reset: {
                    let reset = format_snapshot_reset(
                        row.provider,
                        row.window_kind,
                        row.resets_at,
                        row.observed_at,
                        now_millis / 1_000,
                    );
                    // A stale reading says nothing about the current pace.
                    match projections.get(&stored.id) {
                        Some(&at) if !stale && at > now_millis => format!(
                            "{reset} · full in ~{}",
                            format_duration_seconds((at - now_millis) / 1_000)
                        ),
                        _ => reset,
                    }
                },
                age: format_duration_seconds(age_seconds),
                state: match row.availability {
                    Availability::Unknown => format!("{}{}", row.quality.as_str(), stale_marker),
                    availability => format!(
                        "{} · {}{}",
                        row.quality.as_str(),
                        availability.as_str(),
                        stale_marker
                    ),
                },
                stale,
            }
        })
        .collect();
    windows.sort_by_key(|window| provider_order(window.provider));
    windows
}

fn provider_order(provider: Provider) -> u8 {
    match provider {
        Provider::Codex => 0,
        Provider::Claude => 1,
        Provider::GitHubCopilot => 2,
        Provider::GoogleAntigravity => 3,
        Provider::MistralVibe => 4,
    }
}

/// Below this size the panels cannot show a usable row.
const MIN_WIDTH: u16 = 50;
const MIN_HEIGHT: u16 = 8;
const MAX_STATUS_LINES: usize = 4;

pub fn render(frame: &mut Frame<'_>, state: &DashboardState) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        frame.render_widget(
            Paragraph::new(format!(
                "Terminal too small: the dashboard needs at least {MIN_WIDTH}x{MIN_HEIGHT}. Press q to quit."
            ))
            .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }

    let status = status_lines(&state.poll_status, area.width.saturating_sub(2) as usize);
    let areas = Layout::vertical([
        Constraint::Length(status.len() as u16 + 2),
        Constraint::Min(5),
        Constraint::Length(2),
    ])
    .split(area);
    let overview = Paragraph::new(status.into_iter().map(Line::raw).collect::<Vec<_>>()).block(
        Block::default()
            .title(" Usage overview ")
            .borders(Borders::ALL),
    );
    frame.render_widget(overview, areas[0]);

    if state.showing_help {
        render_help(frame, areas[1]);
    } else if state.managing_providers {
        render_provider_manager(frame, areas[1], state);
    } else if state.providers.iter().all(|provider| !provider.visible) {
        frame.render_widget(
            Paragraph::new("No providers are visible. Press m to manage and restore providers.")
                .style(paint(Color::Yellow))
                .block(
                    Block::default()
                        .title(" Provider windows ")
                        .borders(Borders::ALL),
                ),
            areas[1],
        );
    } else if let Some(message) = &state.error {
        frame.render_widget(
            Paragraph::new(message.as_str())
                .style(paint(Color::Red))
                .block(Block::default().title(" Error ").borders(Borders::ALL)),
            areas[1],
        );
    } else if state.windows.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "No quota snapshots yet. Waiting for Codex/Copilot/Vibe polling or Claude/Antigravity/Vibe ingestion. Press ? for help.",
            )
            .wrap(Wrap { trim: true })
            .style(paint(Color::DarkGray))
            .block(
                Block::default()
                    .title(" Provider windows ")
                    .borders(Borders::ALL),
            ),
            areas[1],
        );
    } else {
        let providers: Vec<_> = state
            .providers
            .iter()
            .filter(|entry| entry.visible)
            .map(|entry| entry.provider)
            .filter(|provider| {
                state
                    .windows
                    .iter()
                    .any(|window| window.provider == *provider)
            })
            .collect();
        if providers.is_empty() {
            let visible: Vec<_> = state
                .providers
                .iter()
                .filter(|entry| entry.visible)
                .map(|entry| provider_label(entry.provider))
                .collect();
            frame.render_widget(
                Paragraph::new(format!(
                    "No quota snapshots yet for {}. Press m to show other providers.",
                    visible.join(", ")
                ))
                .wrap(Wrap { trim: true })
                .style(paint(Color::DarkGray))
                .block(
                    Block::default()
                        .title(" Provider windows ")
                        .borders(Borders::ALL),
                ),
                areas[1],
            );
        } else {
            // Each panel's share of the height follows its row count, so a
            // provider with many windows is not clipped while another panel
            // sits half empty.
            let constraints: Vec<_> = providers
                .iter()
                .map(|provider| {
                    let rows = state
                        .windows
                        .iter()
                        .filter(|window| window.provider == *provider)
                        .count();
                    Constraint::Fill(rows as u16 + PANEL_CHROME_ROWS)
                })
                .collect();
            let panel_areas = Layout::vertical(constraints).split(areas[1]);

            for (provider, area) in providers.into_iter().zip(panel_areas.iter().copied()) {
                render_provider_panel(frame, area, provider, &state.windows);
            }
        }
    }
    let status_line = match &state.notice {
        Some(notice) => Line::styled(notice.clone(), paint(Color::Yellow)),
        None => Line::raw(
            state
                .recent_alert
                .as_deref()
                .unwrap_or("No alerts recorded")
                .to_owned(),
        ),
    };
    let keys_line = Line::raw(if state.showing_help {
        "any key closes help | q quit"
    } else if state.managing_providers {
        "Up/Down or j/k select | [/] move visible | v hide/restore | m/Esc done | q quit"
    } else {
        "m manage providers | r refresh | ? help | q / Esc quit"
    });
    frame.render_widget(
        Paragraph::new(vec![status_line, keys_line]).style(paint(Color::DarkGray)),
        areas[2],
    );
}

/// Splits the provider status into as few lines as the width allows: one line
/// when it fits, otherwise the poll and ingest groups on their own lines, each
/// wrapped between providers.
fn status_lines(status: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if status.chars().count() <= width {
        return vec![status.to_owned()];
    }
    let mut lines = Vec::new();
    for group in status.split(" | ") {
        let mut current = String::new();
        for part in group.split(" · ") {
            let separator = if current.is_empty() { "" } else { " · " };
            if !current.is_empty()
                && current.chars().count() + separator.chars().count() + part.chars().count()
                    > width
            {
                lines.push(std::mem::take(&mut current));
                current.push_str(part);
            } else {
                current.push_str(separator);
                current.push_str(part);
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines.truncate(MAX_STATUS_LINES);
    lines
}

fn render_help(frame: &mut Frame<'_>, area: Rect) {
    let lines: Vec<Line<'_>> = HELP_TEXT.iter().copied().map(Line::raw).collect();
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().title(" Help ").borders(Borders::ALL)),
        area,
    );
}

const HELP_TEXT: &[&str] = &[
    "Keys:  m manage providers   r refresh polled providers now   ? help   q / Esc / Ctrl+C quit",
    "Rows:  fresh = complete reading   partial = no reset time reported   stale = too old to trust",
    "",
    "Provider status in the header, and what to do:",
    "  spawn             program not found: check PATH, --codex-executable, --vibe-app-server",
    "  timeout           the provider CLI did not answer in time: check your network, try r",
    "  not_authenticated sign in with the provider's own CLI (copilot: /login)",
    "  rpc, protocol     the provider rejected the request: sign in again or update its CLI",
    "  unavailable       Vibe reported no subscription budget for the active model or account",
    "  parse, oversize   a status-line or hook payload was rejected: update the agent",
    "  wrapped_command   the relayed status-line formatter failed: run it directly",
    "  config            the settings file was rejected: run `agent-usage-dashboard config path`",
    "  storage           the database could not be written: check --data-dir",
    "  waiting, seen     no status-line update yet, or none since the time shown",
    "",
    "Run `agent-usage-dashboard doctor` for a per-provider check with resolved paths.",
];

fn render_provider_manager(frame: &mut Frame<'_>, area: Rect, state: &DashboardState) {
    let lines: Vec<_> = state
        .providers
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let selected = if index == state.selected_provider {
                ">"
            } else {
                " "
            };
            let visibility = if entry.visible { "visible" } else { "hidden" };
            Line::raw(format!(
                "{selected} {:<26} [{visibility}]",
                provider_label(entry.provider)
            ))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(" Manage providers ")
                .borders(Borders::ALL),
        ),
        area,
    );
}

/// Border rows plus the table header.
const PANEL_CHROME_ROWS: u16 = 3;

/// Which columns fit, chosen from the panel's inner width. Columns are dropped
/// in order of how much they repeat information shown elsewhere: Age (also in
/// the header), then State (stale rows stay highlighted), before the usage bar
/// is shortened and the scope narrowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TableColumns {
    pub scope_width: u16,
    pub compact_usage: bool,
    pub reset_min_width: u16,
    pub age: bool,
    pub state: bool,
}

const WINDOW_WIDTH: u16 = 8;
const FULL_USAGE_WIDTH: u16 = 43;
const COMPACT_USAGE_WIDTH: u16 = 22;
const AGE_WIDTH: u16 = 8;
const STATE_WIDTH: u16 = 24;

pub(crate) fn table_columns(inner_width: u16) -> TableColumns {
    let full = TableColumns {
        scope_width: 24,
        compact_usage: false,
        reset_min_width: 20,
        age: true,
        state: true,
    };
    let candidates = [
        full,
        TableColumns { age: false, ..full },
        TableColumns {
            age: false,
            state: false,
            ..full
        },
        TableColumns {
            age: false,
            state: false,
            scope_width: 16,
            ..full
        },
        TableColumns {
            age: false,
            state: false,
            scope_width: 16,
            compact_usage: true,
            ..full
        },
    ];
    let narrowest = TableColumns {
        scope_width: 12,
        compact_usage: true,
        reset_min_width: 14,
        age: false,
        state: false,
    };
    candidates
        .into_iter()
        .find(|columns| columns.required_width() <= inner_width)
        .unwrap_or(narrowest)
}

impl TableColumns {
    fn usage_width(self) -> u16 {
        if self.compact_usage {
            COMPACT_USAGE_WIDTH
        } else {
            FULL_USAGE_WIDTH
        }
    }

    pub(crate) fn required_width(self) -> u16 {
        let mut columns = 4;
        let mut width = WINDOW_WIDTH + self.scope_width + self.usage_width() + self.reset_min_width;
        if self.age {
            width += AGE_WIDTH;
            columns += 1;
        }
        if self.state {
            width += STATE_WIDTH;
            columns += 1;
        }
        width + (columns - 1)
    }
}

fn render_provider_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    provider: Provider,
    windows: &[WindowView],
) {
    let columns = table_columns(area.width.saturating_sub(2));
    let provider_windows: Vec<_> = windows
        .iter()
        .filter(|window| window.provider == provider)
        .collect();
    let rows = provider_windows.iter().map(|window| {
        let style = if window.stale {
            paint(Color::Yellow)
        } else {
            Style::default()
        };
        let usage = if !window.limited || !columns.compact_usage {
            window.used.clone()
        } else {
            format_usage_compact(window.used_percent)
        };
        let mut cells = vec![
            Cell::from(window.window.clone()),
            Cell::from(window.scope.clone()),
            if window.limited {
                Cell::from(usage).style(paint(usage_color(window.used_percent)))
            } else {
                Cell::from(usage)
            },
            // Without a State column the stale marker moves next to the reset.
            Cell::from(if !columns.state && window.stale {
                format!("{} · stale", window.reset)
            } else {
                window.reset.clone()
            }),
        ];
        if columns.age {
            cells.push(Cell::from(window.age.clone()));
        }
        if columns.state {
            cells.push(Cell::from(window.state.clone()));
        }
        Row::new(cells).style(style)
    });
    let mut titles = vec!["Window", "Scope", "Usage", "Reset"];
    let mut widths = vec![
        Constraint::Length(WINDOW_WIDTH),
        Constraint::Length(columns.scope_width),
        Constraint::Length(columns.usage_width()),
        Constraint::Min(columns.reset_min_width),
    ];
    if columns.age {
        titles.push("Age");
        widths.push(Constraint::Length(AGE_WIDTH));
    }
    if columns.state {
        titles.push("State");
        widths.push(Constraint::Length(STATE_WIDTH));
    }
    let header = Row::new(titles).style(Style::default().add_modifier(Modifier::BOLD));
    // Rows that do not fit are announced instead of vanishing silently.
    let visible_rows = area.height.saturating_sub(PANEL_CHROME_ROWS) as usize;
    let hidden_rows = provider_windows.len().saturating_sub(visible_rows);
    let title = if hidden_rows == 0 {
        format!(" {} windows ", provider_label(provider))
    } else {
        format!(
            " {} windows · {hidden_rows} hidden: enlarge the terminal or press m ",
            provider_label(provider)
        )
    };
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .block(Block::default().title(title).borders(Borders::ALL));
    frame.render_widget(table, area);
}

pub fn should_quit(event: &Event) -> bool {
    matches!(event, Event::Key(key)
        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && (matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) || is_interrupt(key)))
}

/// Raw mode delivers Ctrl+C and Ctrl+D as key events instead of signals, so
/// the conventional terminal interrupts must be recognized explicitly.
fn is_interrupt(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(
            key.code,
            KeyCode::Char('c' | 'C') | KeyCode::Char('d' | 'D')
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardAction {
    Continue,
    Quit,
    /// Ask the polling workers for an immediate refresh.
    Refresh,
}

pub fn handle_event(state: &mut DashboardState, event: &Event) -> DashboardAction {
    let Event::Key(key) = event else {
        return DashboardAction::Continue;
    };
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return DashboardAction::Continue;
    }
    if key.code == KeyCode::Char('q') || is_interrupt(key) {
        return DashboardAction::Quit;
    }
    if state.showing_help {
        state.showing_help = false;
        return DashboardAction::Continue;
    }
    if !state.managing_providers {
        return match key.code {
            KeyCode::Esc => DashboardAction::Quit,
            KeyCode::Char('m') => {
                state.managing_providers = true;
                DashboardAction::Continue
            }
            KeyCode::Char('?' | 'h') => {
                state.showing_help = true;
                DashboardAction::Continue
            }
            KeyCode::Char('r') => DashboardAction::Refresh,
            _ => DashboardAction::Continue,
        };
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('m') => state.managing_providers = false,
        KeyCode::Up | KeyCode::Char('k') => {
            state.selected_provider = state.selected_provider.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.selected_provider =
                (state.selected_provider + 1).min(state.providers.len().saturating_sub(1));
        }
        KeyCode::Char('[') => state.move_selected(true),
        KeyCode::Char(']') => state.move_selected(false),
        KeyCode::Char('v') => {
            if let Some(entry) = state.selected_entry_mut() {
                entry.visible = !entry.visible;
                state.preferences_changed = true;
            }
        }
        _ => {}
    }
    DashboardAction::Continue
}

pub fn run(
    storage: Storage,
    config: AppConfig,
    config_path: PathBuf,
    polling: PollToggles,
    request_refresh: &dyn Fn(),
) -> Result<(), TuiError> {
    runtime::run(storage, config, config_path, polling, request_refresh)
}

#[cfg(test)]
#[path = "tui_tests.rs"]
mod tests;
