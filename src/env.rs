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
    let term_program = var("TERM_PROGRAM");
    if term_program == "iTerm.app" && iterm_has_kitty(&var("TERM_PROGRAM_VERSION")) {
        return Protocol::Kitty;
    }
    protocol_for(
        &var("TERM"),
        &term_program,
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

/// `client_termname client_termtype` from tmux, e.g. `xterm-ghostty ghostty 1.2.0`
/// or `xterm-256color iTerm2 3.7.9`.
pub fn protocol_for_client(s: &str) -> Protocol {
    let mut words = s.split_whitespace();
    if words.any(|w| w == "iTerm2") && words.next().is_some_and(iterm_has_kitty) {
        return Protocol::Kitty;
    }
    protocol_for(s, "", false)
}

/// iTerm2 speaks the kitty graphics protocol with Unicode placeholders from
/// 3.7; 3.7.7 fixed placeholder rows >= 283, which tall images use.
fn iterm_has_kitty(version: &str) -> bool {
    // "3.7.9", "3.7.10beta3": leading digits of each dot-separated part.
    let mut parts = version.trim().split('.').map(|p| {
        let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().unwrap_or(0)
    });
    let v = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    v >= (3, 7, 7)
}

/// Whether replies from the outer terminal will reach this pane. tmux types
/// whatever the terminal sends into the *active* pane of each attached
/// client, so that holds only while this pane is every client's active pane.
/// False if tmux can't be asked.
pub fn replies_reach_pane() -> bool {
    let _s = span!("tmux replies_reach_pane");
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return false;
    };
    let Ok(out) = Command::new("tmux")
        .args(["list-clients", "-F", "#{pane_id}"])
        .output()
    else {
        return false;
    };
    out.status.success() && all_clients_on(&String::from_utf8_lossy(&out.stdout), &pane)
}

/// Whether any tmux client is attached (true if tmux can't be asked).
pub fn any_client_attached() -> bool {
    Command::new("tmux")
        .args(["list-clients", "-F", "x"])
        .output()
        .map(|o| !o.status.success() || !o.stdout.is_empty())
        .unwrap_or(true)
}

/// Whether we're on the far end of an ssh connection (outside tmux, where
/// the environment describes this terminal session).
pub fn over_ssh() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
}

/// `list-clients -F '#{pane_id}'` output: true if there is at least one
/// client and every one shows `pane`.
pub fn all_clients_on(list: &str, pane: &str) -> bool {
    let mut panes = list
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .peekable();
    panes.peek().is_some() && panes.all(|p| p == pane)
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
    let _s = span!("tmux pane_origin");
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
        assert_eq!(
            protocol_for_client("xterm-256color iTerm2 3.7.9\n"),
            Protocol::Kitty
        );
        assert_eq!(
            protocol_for_client("xterm-256color iTerm2 3.7.6\n"),
            Protocol::Iterm
        );
    }

    #[test]
    fn iterm_versions() {
        assert!(iterm_has_kitty("3.7.7"));
        assert!(iterm_has_kitty("3.7.10beta3"));
        assert!(iterm_has_kitty("3.8.0"));
        assert!(iterm_has_kitty("4"));
        assert!(!iterm_has_kitty("3.7.6"));
        assert!(!iterm_has_kitty("3.5.0"));
        assert!(!iterm_has_kitty(""));
    }

    #[test]
    fn clients_on_pane() {
        assert!(all_clients_on("%3\n", "%3"));
        assert!(all_clients_on("%3\n%3\n", "%3"));
        assert!(!all_clients_on("%3\n%1\n", "%3"));
        assert!(!all_clients_on("%1\n", "%3"));
        assert!(!all_clients_on("", "%3"));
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
