use std::sync::OnceLock;

use ratatui::style::{Color, Style};

use crate::domain::{Provider, WindowKind};

const USAGE_BAR_WIDTH: usize = 16;
const ORANGE: Color = Color::Rgb(255, 165, 0);

pub(super) fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Codex => "Codex",
        Provider::Claude => "Claude",
        Provider::GitHubCopilot => "GitHub Copilot",
        Provider::GoogleAntigravity => "Google AI · Antigravity",
        Provider::MistralVibe => "Mistral Vibe",
    }
}

pub(super) fn window_label(kind: WindowKind, duration: Option<i64>) -> String {
    match kind {
        WindowKind::Rolling5h => "5 hours".into(),
        WindowKind::Rolling7d => "7 days".into(),
        WindowKind::Spend => "Spend".into(),
        WindowKind::Monthly => "Monthly".into(),
        WindowKind::Other => duration
            .map(|value| format!("{} min", value / 60))
            .unwrap_or_else(|| "Other".into()),
    }
}

pub(super) fn humanize_scope(scope_key: &str) -> String {
    let label = scope_key.replace(['_', '-'], " ");
    let mut chars = label.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => label,
    }
}

pub(super) fn format_usage(used_percent: f64) -> String {
    let clamped = used_percent.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * USAGE_BAR_WIDTH as f64).round() as usize;
    format!(
        "[{}{}] {:.1}% used, {:.1}% left",
        "█".repeat(filled),
        "░".repeat(USAGE_BAR_WIDTH - filled),
        used_percent,
        (100.0 - used_percent).clamp(0.0, 100.0)
    )
}

/// A shorter bar for narrow terminals: at most 22 columns.
pub(super) fn format_usage_compact(used_percent: f64) -> String {
    const WIDTH: usize = 8;
    let clamped = used_percent.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * WIDTH as f64).round() as usize;
    format!(
        "[{}{}] {:.1}% used",
        "█".repeat(filled),
        "░".repeat(WIDTH - filled),
        used_percent
    )
}

/// Foreground styling that honors the `NO_COLOR` convention
/// (<https://no-color.org>): any non-empty value disables color, and state
/// stays readable through the text markers and the bar itself.
pub(super) fn paint(color: Color) -> Style {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled =
        *ENABLED.get_or_init(|| std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()));
    paint_when(enabled, color)
}

pub(super) fn paint_when(enabled: bool, color: Color) -> Style {
    if enabled {
        Style::default().fg(color)
    } else {
        Style::default()
    }
}

pub(super) fn usage_color(used_percent: f64) -> Color {
    if used_percent > 90.0 {
        Color::Red
    } else if used_percent > 75.0 {
        ORANGE
    } else if used_percent > 50.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}
