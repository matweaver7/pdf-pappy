//! Environment detection: tmux and its passthrough setting.

use std::process::Command;

pub fn in_tmux() -> bool {
    let tmux = std::env::var("TMUX")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let term = std::env::var("TERM").unwrap_or_default();
    tmux || term.starts_with("tmux") || term.starts_with("screen")
}

pub const PASSTHROUGH_HINT: &str =
    "tmux passthrough is off — run: tmux set -g allow-passthrough all";

/// Returns `Some(warning)` if we're in tmux and passthrough looks disabled.
/// Never fails hard: if `tmux` can't be queried, we assume it's fine.
pub fn passthrough_warning() -> Option<&'static str> {
    let query = |scope: &str| -> Option<String> {
        let out = Command::new("tmux")
            .args(["show", scope, "allow-passthrough"])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let pane = query("-pv");
    let global = query("-gv");
    if pane.is_none() && global.is_none() {
        return None;
    }
    // Pane-level option overrides global when set (non-empty).
    let effective = match pane.as_deref() {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => global.unwrap_or_default(),
    };
    (!passthrough_enabled(&effective)).then_some(PASSTHROUGH_HINT)
}

/// Absolute (col, row) of this pane's top-left cell in the outer terminal.
/// Queried fresh before every image so moved/swapped panes are handled.
pub fn pane_origin() -> Option<(u16, u16)> {
    let mut cmd = Command::new("tmux");
    cmd.args(["display", "-p"]);
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        cmd.args(["-t", &pane]);
    }
    cmd.arg("#{pane_left} #{pane_top} #{status} #{status-position}");
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_origin(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_origin(s: &str) -> Option<(u16, u16)> {
    let mut it = s.split_whitespace();
    let left: u16 = it.next()?.parse().ok()?;
    let top: u16 = it.next()?.parse().ok()?;
    let status_lines = match it.next()? {
        "off" => 0,
        "on" => 1,
        n => n.parse().unwrap_or(1),
    };
    let at_top = it.next() == Some("top");
    Some((left, top + if at_top { status_lines } else { 0 }))
}

pub fn passthrough_enabled(value: &str) -> bool {
    matches!(value.trim(), "on" | "all")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_values() {
        assert!(passthrough_enabled("on"));
        assert!(passthrough_enabled("all\n"));
        assert!(!passthrough_enabled("off"));
        assert!(!passthrough_enabled(""));
    }

    #[test]
    fn origin() {
        assert_eq!(parse_origin("0 0 on bottom\n"), Some((0, 0)));
        assert_eq!(parse_origin("81 12 on top"), Some((81, 13)));
        assert_eq!(parse_origin("5 3 2 top"), Some((5, 5)));
        assert_eq!(parse_origin("5 3 off top"), Some((5, 3)));
        assert_eq!(parse_origin("garbage"), None);
    }
}
