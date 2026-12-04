//! Environment detection: tmux, its passthrough setting, and which image
//! protocol the (outer) terminal speaks.

use crate::graphics::Protocol;
use std::process::Command;

/// Pick an image protocol from the environment. Never queries the terminal
/// itself (a reply could be misread as keystrokes); `--protocol` overrides.
pub fn detect_protocol(tmux: bool) -> Protocol {
    if tmux {
        // Inside tmux, TERM/TERM_PROGRAM describe tmux and KITTY_WINDOW_ID may
        // be stale from whichever terminal started the server, so ask tmux
        // about the client this pane is shown on.
        let mut cmd = Command::new("tmux");
        cmd.args(["display", "-p"]);
        if let Ok(pane) = std::env::var("TMUX_PANE") {
            cmd.args(["-t", &pane]);
        }
        cmd.arg("#{client_termname} #{client_termtype}");
        return match cmd.output() {
            Ok(out) if out.status.success() => {
                protocol_for_client(&String::from_utf8_lossy(&out.stdout))
            }
            _ => Protocol::Iterm,
        };
    }
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    protocol_for(
        &var("TERM"),
        &var("TERM_PROGRAM"),
        std::env::var_os("KITTY_WINDOW_ID").is_some(),
    )
}

pub fn protocol_for(term: &str, term_program: &str, kitty_window: bool) -> Protocol {
    let kittyish = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.contains("kitty") || s.contains("ghostty")
    };
    if kitty_window || kittyish(term) || kittyish(term_program) {
        Protocol::Kitty
    } else {
        Protocol::Iterm
    }
}

/// `client_termname client_termtype` from tmux, e.g. `xterm-ghostty ghostty 1.2.0`.
pub fn protocol_for_client(s: &str) -> Protocol {
    protocol_for(s, "", false)
}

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
    fn protocols() {
        assert_eq!(protocol_for("xterm-kitty", "", false), Protocol::Kitty);
        assert_eq!(
            protocol_for("xterm-ghostty", "ghostty", false),
            Protocol::Kitty
        );
        assert_eq!(protocol_for("xterm-256color", "", true), Protocol::Kitty);
        assert_eq!(
            protocol_for("xterm-256color", "iTerm.app", false),
            Protocol::Iterm
        );
        assert_eq!(
            protocol_for("xterm-256color", "WezTerm", false),
            Protocol::Iterm
        );
        assert_eq!(
            protocol_for_client("xterm-ghostty ghostty 1.2.0\n"),
            Protocol::Kitty
        );
        assert_eq!(
            protocol_for_client("xterm-256color iTerm2 3.5.0\n"),
            Protocol::Iterm
        );
        assert_eq!(protocol_for_client(""), Protocol::Iterm);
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
