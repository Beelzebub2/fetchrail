use super::*;

pub(super) fn can_parallelize(probe: &ProbeResult) -> bool {
    probe.total_bytes.is_some() && probe.accepts_ranges && probe.validator.is_some()
}

pub(super) fn plan_connections(
    probe: &ProbeResult,
    requested_connections: Option<usize>,
    current_connections: usize,
    min_segment_bytes: u64,
) -> (usize, usize) {
    let requested = requested_connections
        .unwrap_or(current_connections)
        .clamp(1, 32);
    let connections = if let Some(total) = probe.total_bytes {
        if can_parallelize(probe) {
            suggested_connection_count(total, requested, min_segment_bytes)
        } else {
            1
        }
    } else {
        1
    };
    (requested, connections)
}

pub(super) fn plan_ranges(
    probe: &ProbeResult,
    is_remote: bool,
    connection_count: usize,
    min_segment_bytes: u64,
    test_range_plan: Option<&str>,
    saved_manifest: Option<&PartManifest>,
) -> Vec<ByteRange> {
    let total = probe.total_bytes;
    let base_count = if is_remote && probe.accepts_ranges {
        // FTP/SFTP starts a new authenticated session for every segment.
        // Excess HTTP-style micro-ranges would waste SSH/TLS handshakes.
        // Give very large transfers a small extra work queue to balance
        // slow peers without paying hundreds of reconnection costs.
        if total.is_some_and(|total| total >= 512 * 1024 * 1024) {
            (connection_count * 2).min(32)
        } else {
            connection_count
        }
    } else if can_parallelize(probe) {
        queued_range_count(total.unwrap_or(0), connection_count, min_segment_bytes)
    } else {
        connection_count
    };

    let planned_count = if let (Some(plan), true) = (test_range_plan, can_parallelize(probe)) {
        match plan {
            "fixed" => connection_count,
            "double" => suggested_connection_count(
                total.unwrap_or(0),
                (connection_count * 2).min(32),
                min_segment_bytes,
            ),
            "64m" => (total.unwrap_or(0).div_ceil(64 * 1024 * 1024).min(512) as usize)
                .max(connection_count),
            "128m" => (total.unwrap_or(0).div_ceil(128 * 1024 * 1024).min(512) as usize)
                .max(connection_count),
            other => other
                .strip_prefix("ranges=")
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|count| (1..=512).contains(count))
                .unwrap_or(base_count)
                .max(connection_count),
        }
    } else {
        base_count
    };

    let mut ranges = match total {
        Some(total) => split_ranges(total, planned_count),
        None => vec![ByteRange {
            start: 0,
            end: u64::MAX,
        }],
    };

    // A tuning change must never repartition or erase an existing resumable transfer.
    if let (Some(total), Some(_), Some(saved)) = (total, &probe.validator, saved_manifest) {
        if saved.total_bytes == probe.total_bytes
            && saved.validator == probe.validator
            && saved.accepts_ranges == probe.accepts_ranges
            && !saved.ranges.is_empty()
            && valid_manifest_ranges(saved, total)
        {
            ranges = saved.ranges.clone();
        }
    }

    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(total: Option<u64>, accepts_ranges: bool, validator: Option<&str>) -> ProbeResult {
        ProbeResult {
            total_bytes: total,
            accepts_ranges,
            suggested_file_name: None,
            validator: validator.map(Validator::from),
            final_url: Some(Url::parse("https://files.example.test/archive.bin").unwrap()),
        }
    }

    #[test]
    fn etag_and_last_modified_probes_split_parallel_and_queue_ranges() {
        let mib = 1024 * 1024;
        for validator in ["\"v1-etag\"", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            let p = probe(Some(512 * mib), true, Some(validator));
            let (requested, connections) = plan_connections(&p, Some(8), 4, mib);
            assert_eq!(requested, 8);
            assert_eq!(connections, 8);
            let ranges = plan_ranges(&p, false, connections, mib, None, None);
            assert_eq!(ranges.len(), 8);
            assert_eq!(ranges[0].start, 0);
            assert_eq!(ranges.last().unwrap().end, 512 * mib - 1);
        }
    }

    #[test]
    fn missing_validator_or_unknown_size_forces_single_stream() {
        let mib = 1024 * 1024;
        let validatorless = probe(Some(256 * mib), true, None);
        assert_eq!(plan_connections(&validatorless, Some(16), 4, mib), (16, 1));
        assert_eq!(
            plan_ranges(&validatorless, false, 1, mib, None, None),
            vec![ByteRange {
                start: 0,
                end: 256 * mib - 1
            }]
        );

        let unknown_size = probe(None, true, Some("\"v1\""));
        assert_eq!(plan_connections(&unknown_size, Some(16), 4, mib), (16, 1));
        assert_eq!(
            plan_ranges(&unknown_size, false, 1, mib, None, None),
            vec![ByteRange {
                start: 0,
                end: u64::MAX
            }]
        );
    }

    #[test]
    fn remote_protocols_cap_queue_to_avoid_excess_handshakes() {
        let mib = 1024 * 1024;
        let small_remote = probe(Some(256 * mib), true, Some("\"remote-mtime\""));
        assert_eq!(
            plan_ranges(&small_remote, true, 4, mib, None, None).len(),
            4
        );

        let large_remote = probe(Some(2048 * mib), true, Some("\"remote-mtime\""));
        assert_eq!(
            plan_ranges(&large_remote, true, 8, mib, None, None).len(),
            16
        );
    }

    #[test]
    fn matching_saved_manifest_is_reused_across_tuning_changes_and_mismatch_repartitions() {
        let mib = 1024 * 1024;
        let p = probe(Some(256 * mib), true, Some("\"v2\""));
        let saved = PartManifest {
            total_bytes: Some(256 * mib),
            ranges: split_ranges(256 * mib, 4),
            validator: Some(Validator::from("\"v2\"")),
            version: 2,
            final_url_sha256: None,
            accepts_ranges: true,
            shared_staging: false,
        };
        let reused = plan_ranges(&p, false, 16, mib, Some("ranges=32"), Some(&saved));
        assert_eq!(reused.len(), 4);

        let stale = PartManifest {
            validator: Some(Validator::from("\"v1\"")),
            ..saved
        };
        let repartitioned = plan_ranges(&p, false, 16, mib, None, Some(&stale));
        assert_eq!(repartitioned.len(), 16);
    }
}
