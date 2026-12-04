use super::*;

/// A browser capture keeps its verified full GET, including single-use
/// responses, as worker 0. Plan ranges only when the server could split this
/// representation; the first range response then proves or refuses that while
/// the original keeps streaming (see `grow`). Nothing waits on a probe and the
/// verified response is never thrown away.
pub(super) fn plan(mut verified: ProbeResult, primary: &grow::Primary) -> ProbeResult {
    let refuses_ranges = matches!(&primary.response, grow::FirstResponse::Ready(response)
        if response
            .0
            .headers()
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("none")));
    verified.accepts_ranges = verified.accepts_ranges
        || (verified.validator.is_some()
            && verified.total_bytes.is_some_and(|total| total > 1)
            && ORIGIN_REQUEST_LIMIT.load(Ordering::Acquire) >= 2
            && !refuses_ranges);
    verified
}

/// A capture without its verified response (released while its prompt waited,
/// or after a restart) requests the file again. The answer must be the file
/// the browser handed over, by the identity its verification relied on.
pub(super) fn same_file(verified: &ProbeResult, probe: &ProbeResult) -> bool {
    verified.final_url.is_some()
        && verified.final_url == probe.final_url
        && verified
            .total_bytes
            .is_none_or(|size| probe.total_bytes == Some(size))
        && verified.validator.is_some()
        && verified.validator == probe.validator
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(size: Option<u64>, validator: Option<&str>, name: Option<&str>) -> ProbeResult {
        ProbeResult {
            total_bytes: size,
            accepts_ranges: true,
            suggested_file_name: name.map(Into::into),
            validator: validator.map(|value| Validator(value.into())),
            final_url: Some(Url::parse("https://example.test/a.bin").unwrap()),
        }
    }

    // A capture that lost its verified response (released while its prompt
    // waited, or after a restart) asks again; only the same file may continue.
    #[test]
    fn a_new_request_must_return_the_file_the_browser_handed_over() {
        let tagged = probe(Some(100), Some("\"v1\""), None);
        assert!(same_file(
            &tagged,
            &probe(Some(100), Some("\"v1\""), Some("a.bin"))
        ));
        assert!(
            !same_file(&tagged, &probe(Some(100), Some("\"v2\""), None)),
            "changed ETag"
        );
        assert!(
            !same_file(&tagged, &probe(Some(99), Some("\"v1\""), None)),
            "changed size"
        );
        assert!(
            !same_file(&tagged, &probe(Some(100), None, None)),
            "identity lost"
        );
        // A live verified body can be streamed without a validator. A replay
        // cannot establish that it still contains the bytes we verified.
        let named = probe(Some(100), None, Some("a.bin"));
        assert!(!same_file(&named, &probe(Some(100), None, Some("a.bin"))));
        // A verified response of unknown length is checked by its validator.
        let unknown_size = probe(None, Some("\"v1\""), None);
        assert!(same_file(
            &unknown_size,
            &probe(Some(100), Some("\"v1\""), None)
        ));
        assert!(!same_file(
            &unknown_size,
            &probe(Some(100), Some("\"v2\""), None)
        ));
    }

    #[test]
    fn replay_checks_the_final_resource_even_with_matching_metadata() {
        let mut verified = probe(Some(100), Some("\"v1\""), None);
        verified.final_url = Some(Url::parse("https://example.test/first.bin").unwrap());
        let mut replayed = verified.clone();
        assert!(same_file(&verified, &replayed));
        replayed.final_url = Some(Url::parse("https://example.test/second.bin").unwrap());
        assert!(!same_file(&verified, &replayed));
    }
}
