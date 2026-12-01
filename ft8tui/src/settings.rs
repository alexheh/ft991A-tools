//! Saved settings, shared with ft8cq.py and ft8cq.sh: `callsign` and `grid` are one-line files in
//! $XDG_CONFIG_HOME/ft991a-ft8/ (default ~/.config/ft991a-ft8/).

use std::io;
use std::path::{Path, PathBuf};

fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("ft991a-ft8")
}

pub fn callsign_path() -> PathBuf {
    config_dir().join("callsign")
}

pub fn grid_path() -> PathBuf {
    config_dir().join("grid")
}

/// Upper-cases and checks a callsign. Only standard FT8 calls (optionally /P or /R) are
/// accepted: others are sent as hashes, which the QSO logic does not handle.
pub fn parse_call(s: &str) -> Option<String> {
    let call = s.trim().to_ascii_uppercase();
    let base = call.strip_suffix("/P").or_else(|| call.strip_suffix("/R")).unwrap_or(&call);
    let b = base.as_bytes();
    // prefix of 1-2 characters (not two digits), a digit, then 1-3 letters
    let ok = (1..=2).any(|n| {
        b.len() > n + 1
            && b.len() <= n + 4
            && b[..n].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && b[..n].iter().any(|c| c.is_ascii_uppercase())
            && b[n].is_ascii_digit()
            && b[n + 1..].iter().all(|c| c.is_ascii_uppercase())
    });
    ok.then_some(call)
}

/// Upper-cases and checks a Maidenhead locator. FT8 sends 4 characters, so a 6-character
/// locator is shortened. "RR73" is refused because FT8 reads it as a sign-off.
pub fn parse_grid(s: &str) -> Option<String> {
    let grid = s.trim().to_ascii_uppercase();
    let b = grid.as_bytes();
    let field = |c: &u8| (b'A'..=b'R').contains(c);
    let subsquare = |c: &u8| (b'A'..=b'X').contains(c);
    let ok = (b.len() == 4 || b.len() == 6)
        && b[..2].iter().all(field)
        && b[2..4].iter().all(u8::is_ascii_digit)
        && b[4..].iter().all(subsquare);
    (ok && &b[..4] != b"RR73").then(|| grid[..4].to_string())
}

/// Reads a saved setting; a missing or invalid one counts as unset.
pub fn load(path: &Path, parse: fn(&str) -> Option<String>) -> Option<String> {
    parse(&std::fs::read_to_string(path).ok()?)
}

pub fn save(path: &Path, value: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{value}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_standard_calls() {
        for c in ["Q1AB", "Q1A", "QA0ABC", "1Q2AB", "Q2AB", "Q4XYZ/P", "Q9XYZ/R"] {
            assert_eq!(parse_call(c).as_deref(), Some(c));
        }
        assert_eq!(parse_call("  q1abc\n").as_deref(), Some("Q1ABC"));
    }

    #[test]
    fn rejects_the_rest() {
        for c in ["", "N0CALL", "HELLO", "12345", "Q1", "QA0ABCD", "Q1AB/MM", "Q1 AB", "CQ", "991A", "ÅÄ1A"] {
            assert_eq!(parse_call(c), None, "{c:?}");
        }
    }

    #[test]
    fn checks_grids() {
        for (input, want) in [("AA00", "AA00"), (" fn31\n", "FN31"), ("FN31pr", "FN31"), ("RR99", "RR99")] {
            assert_eq!(parse_grid(input).as_deref(), Some(want), "{input:?}");
        }
        for g in ["", "FN3", "FN311", "SA00", "AS00", "A100", "FNAA", "FN31YZ", "FN3100", "RR73", "ÅÄ00"] {
            assert_eq!(parse_grid(g), None, "{g:?}");
        }
    }

    #[test]
    fn saves_and_loads() {
        let dir = std::env::temp_dir().join(format!("ft8tui_settings_{}", std::process::id()));
        let path = dir.join("sub/callsign");
        assert_eq!(load(&path, parse_call), None);
        save(&path, "Q1ABC").unwrap();
        assert_eq!(load(&path, parse_call).as_deref(), Some("Q1ABC"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
