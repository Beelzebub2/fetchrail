use super::*;

/// A browser capture keeps its verified full GET, including single-use
/// responses, as worker 0. Plan ranges only when the server could split this
/// representation; the first range response then proves or refuses that while
/// the original keeps streaming (see `grow`). Nothing waits on a probe and the
/// verified response is never thrown away.
pub(super) fn plan(mut verified: ProbeResult, primary: &grow::Primary) -> ProbeResult {
    let refuses_ranges = primary
        .response
        .0
        .headers()
        .get(header::ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"));
    verified.accepts_ranges = verified.accepts_ranges
        || (verified.validator.is_some()
            && verified.total_bytes.is_some_and(|total| total > 1)
            && ORIGIN_REQUEST_LIMIT.load(Ordering::Acquire) >= 2
            && !refuses_ranges);
    verified
}
