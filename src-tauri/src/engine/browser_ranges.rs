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
    verified
        .total_bytes
        .is_none_or(|size| probe.total_bytes == Some(size))
        && match &verified.validator {
            Some(validator) => probe.validator.as_ref() == Some(validator),
            None => {
                verified.total_bytes.is_some()
                    && probe.suggested_file_name == verified.suggested_file_name
            }
        }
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
            final_url: None,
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
        // Without a validator, the size and server filename were the identity.
        let named = probe(Some(100), None, Some("a.bin"));
        assert!(same_file(&named, &probe(Some(100), None, Some("a.bin"))));
        assert!(!same_file(
            &named,
            &probe(Some(100), None, Some("login.bin"))
        ));
        assert!(
            !same_file(&named, &probe(None, None, Some("a.bin"))),
            "size unknown"
        );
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
}
