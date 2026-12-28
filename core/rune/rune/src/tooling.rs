//! No-op tooling stubs (UniDTK omits `rune-devtools`).

use std::panic::Location;
use std::time::{Duration, Instant};

static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

pub fn process_age() -> Duration {
    PROCESS_START.get_or_init(Instant::now).elapsed()
}

pub(crate) fn ensure_runtime_hooks() {}
pub(crate) fn ensure_registered() {}
pub(crate) fn ensure_window_hooks() {}
#[allow(dead_code)]
pub(crate) fn ensure_mobile_inspect_hooks() {}

pub mod perf_warn {
    use super::Location;

    #[allow(dead_code)]
    pub fn text_wrap_ignored(_method: &str, _site: &Location<'_>) {}
    #[allow(dead_code)]
    pub fn text_align_ignored(_method: &str, _site: &Location<'_>) {}
    #[allow(dead_code)]
    pub fn virtual_rows_append_broken(
        _path: &str,
        _site: Option<&Location<'_>>,
        _index: usize,
        _expected: &str,
        _actual: &str,
    ) {
    }
    #[allow(dead_code)]
    pub fn reveal_selected_on_virtual_rows(_path: &str, _site: Option<&Location<'_>>) {}
    #[allow(dead_code)]
    pub fn memo_key_replaced(_id: &str, _existing: &str, _site: &Location<'_>) {}
    #[allow(dead_code)]
    pub fn memo_id_reused(_id: &str, _site: &Location<'_>) {}
}
