//! Native path rules shared by discovery and the independent receiver.
//! Never clean up or rename a component of a verified torrent.
pub(crate) const UNSAFE: &str = "unsafe native filename";
pub(crate) const MAX_DEPTH: usize = 63;

pub(crate) fn valid(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && !value.contains(['/', '\\', ':'])
        && !value.chars().any(char::is_control)
}
