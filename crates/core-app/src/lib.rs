//! core-app — the clipmesh engine shared by the `clipd` CLI and the tray app:
//! settings and paired devices on disk, the real system clipboard, and the sync
//! engine.

pub mod clipboard;
pub mod config;
pub mod engine;
pub mod pair;
pub mod sensitive;

/// Makes peer text safe to print: control characters (including terminal escape
/// sequences) are shown escaped instead of being executed by the terminal.
pub fn printable(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::printable;

    #[test]
    fn control_chars_are_escaped() {
        assert_eq!(printable("hi\u{1b}[2Jx"), "hi\\u{1b}[2Jx");
        assert_eq!(printable("tab\there"), "tab\\there");
        assert_eq!(printable("wörld 🌍"), "wörld 🌍");
    }
}
