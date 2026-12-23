use super::*;

#[tokio::test]
async fn safe_health_observes_real_catalog_failure_and_hash_mismatch_without_source_text() {
    let root = std::env::temp_dir().join(format!("fetchrail-health-fault-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).await.unwrap();
    let blocked = root.join("blocked");
    fs::write(&blocked, b"preserved").await.unwrap();
    let health = crate::health::Health::default();
    health.accepted();
    let result = {
        let span = health.guard(crate::health::Phase::Catalog);
        let result = write_json_atomic(&blocked.join("catalog.json"), &vec![1u8]).await;
        span.observe(&result);
        result
    };
    let error = result.unwrap_err();
    health.cause(error.health_cause(health.failed_phase()));
    let report = health.snapshot(false);
    assert!(report
        .causes
        .iter()
        .any(|(cause, n)| *cause == crate::health::Cause::Catalog && *n == 1));
    assert!(report.durable_completed_ms.is_none());
    let path = root.join("signed-source-secret.bin");
    fs::write(&path, b"payload").await.unwrap();
    let error = verify_file_hash(&path, &"0".repeat(64), &CancellationToken::new()).unwrap_err();
    health.cause(error.health_cause(None));
    let json = serde_json::to_string(&health.snapshot(false)).unwrap();
    assert!(json.contains("integrity"));
    assert!(!json.contains("signed-source-secret"));
    assert_eq!(fs::read(blocked).await.unwrap(), b"preserved");
    fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn initial_checkpoints_spread_without_extending_the_recovery_window() {
    for workers in 1..=32 {
        let mut seen = std::collections::HashSet::new();
        for index in 0..workers {
            let delay = initial_checkpoint_interval(index, workers, 64 * 1024 * 1024);
            assert!(delay > Duration::ZERO && delay <= CHECKPOINT_INTERVAL);
            assert!(seen.insert(delay));
            assert_eq!(
                delay,
                initial_checkpoint_interval(index + workers, workers, 64 * 1024 * 1024)
            );
        }
        assert_eq!(seen.len(), workers);
    }
    assert_eq!(
        initial_checkpoint_interval(0, 0, 64 * 1024 * 1024),
        CHECKPOINT_INTERVAL
    );
    assert_eq!(
        initial_checkpoint_interval(usize::MAX, 1, 64 * 1024 * 1024),
        CHECKPOINT_INTERVAL
    );
    assert!(initial_checkpoint_interval(usize::MAX, usize::MAX, u64::MAX) <= CHECKPOINT_INTERVAL);
    for workers in [1, 8, 16, 32] {
        for index in 0..workers {
            assert_eq!(
                initial_checkpoint_interval(index, workers, 0),
                CHECKPOINT_INTERVAL
            );
            assert_eq!(
                initial_checkpoint_interval(index, workers, 64 * 1024 * 1024 - 1),
                CHECKPOINT_INTERVAL
            );
        }
    }
}

#[test]
fn private_assembly_suffix_preserves_type_and_keeps_extensionless_names() {
    for (name, suffix) in [
        ("archive.rar", ".fetchrail-part.rar"),
        ("archive.tar.GZ", ".fetchrail-part.GZ"),
        ("report-Ω.pdf", ".fetchrail-part.pdf"),
        ("README", ".fetchrail-part"),
        (".hidden", ".fetchrail-part"),
    ] {
        assert_eq!(private_assembly_suffix(name), suffix);
    }
}

#[cfg(all(windows, feature = "test-tools"))]
#[test]
fn scan_overlap_observes_provider_changes_without_blocking_remediation() {
    use std::io::{Seek, SeekFrom, Write};
    let root = std::env::temp_dir().join(format!("fetchrail-overlap-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("owned.bin");
    let bytes = vec![0x5a; 1024 * 1024];
    let expected = format!("{:x}", Sha256::digest(&bytes));
    for action in [
        "unchanged",
        "ads",
        "mutate",
        "restore",
        "truncate",
        "delete",
        "reject",
        "slow",
        "cancel",
    ] {
        std::fs::write(&path, &bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .sync_all()
            .unwrap();
        let (identity, total, inspected) = open_publication_file(&path).unwrap();
        drop(inspected);
        let trace = Arc::new(trace::Trace::default());
        let health = crate::health::Health::default();
        let cancel = CancellationToken::new();
        let result = verify_during_attachment(
            &path,
            &identity,
            total,
            b"",
            None,
            Some(&expected),
            &cancel,
            Some(&health),
            Some(trace.clone()),
            || {
                match action {
                    "slow" => std::thread::sleep(Duration::from_millis(120)),
                    "cancel" => cancel.cancel(),
                    "ads" => std::fs::write(
                        format!("{}:Zone.Identifier", path.display()),
                        b"[ZoneTransfer]\r\nZoneId=3\r\n",
                    )?,
                    "mutate" | "restore" => {
                        let mut file = std::fs::OpenOptions::new().write(true).open(&path)?;
                        file.seek(SeekFrom::Start(123))?;
                        file.write_all(b"changed")?;
                        if action == "restore" {
                            file.seek(SeekFrom::Start(123))?;
                            file.write_all(&bytes[123..130])?;
                        }
                    }
                    "truncate" => std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)?
                        .set_len(4096)?,
                    "delete" => std::fs::remove_file(&path)?,
                    "reject" => {
                        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                    }
                    _ => {}
                }
                Ok(())
            },
        );
        let report = health.snapshot(false);
        assert!(
            report.durable_completed_ms.is_none(),
            "Verification alone cannot acknowledge catalog durability"
        );
        assert!(report
            .stages
            .iter()
            .any(|stage| stage.phase == crate::health::Phase::Attachment));
        if action == "slow" {
            assert!(report.stages.iter().any(|stage| stage.phase
                == crate::health::Phase::Attachment
                && stage.max_ms >= 100));
        }
        if action == "cancel" {
            assert!(matches!(&result, Err(EngineError::Cancelled)));
        }
        if ["unchanged", "ads", "restore", "slow"].contains(&action) {
            let proof = result
                .unwrap()
                .expect("Local NTFS test must grant observation");
            assert_eq!(proof.sha256, expected);
            assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
            if action == "restore" {
                assert_eq!(trace.snapshot()["spans"]["verification"]["calls"], 2);
            }
            drop(proof);
        } else {
            assert!(
                result.is_err(),
                "Changed, deleted or rejected content must not publish"
            );
        }
        if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
    }
    std::fs::write(&path, &bytes).unwrap();
    let watches = (0..4)
        .map(|_| {
            let (_, _, file) =
                open_publication_file_with_access(&path, PublicationAccess::Observe).unwrap();
            crate::platform::ScanWatch::new(file)
                .expect("Local NTFS must support shared read observation")
        })
        .collect::<Vec<_>>();
    let (_, _, fifth) =
        open_publication_file_with_access(&path, PublicationAccess::Observe).unwrap();
    assert!(
        crate::platform::ScanWatch::new(fifth).is_none(),
        "At most four scans can add concurrent hash readers"
    );
    drop(watches);
    for mapping_before_watch in [true, false] {
        use std::os::windows::io::AsRawHandle;
        use windows::{
            core::PCWSTR,
            Win32::{
                Foundation::{CloseHandle, HANDLE},
                System::Memory::{
                    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE,
                    PAGE_READWRITE,
                },
            },
        };
        std::fs::write(&path, &bytes).unwrap();
        let writable = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut watch = if mapping_before_watch {
            None
        } else {
            let (_, _, file) =
                open_publication_file_with_access(&path, PublicationAccess::Observe).unwrap();
            Some(crate::platform::ScanWatch::new(file).unwrap())
        };
        let mapping = unsafe {
            CreateFileMappingW(
                HANDLE(writable.as_raw_handle()),
                None,
                PAGE_READWRITE,
                0,
                0,
                PCWSTR::null(),
            )
        }
        .unwrap();
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0) };
        assert!(!view.Value.is_null());
        drop(writable);
        if mapping_before_watch {
            let (_, _, file) =
                open_publication_file_with_access(&path, PublicationAccess::Observe).unwrap();
            watch = crate::platform::ScanWatch::new(file);
        }
        unsafe {
            *(view.Value as *mut u8) = 0x33;
        }
        assert!(
            watch.as_ref().is_none_or(|watch| !watch.unchanged()),
            "Writable mappings must refuse or break the notification"
        );
        unsafe {
            UnmapViewOfFile(view).unwrap();
            CloseHandle(mapping).unwrap();
        }
        drop(watch);
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(&root).unwrap();
}

fn record(destination: &Path) -> DownloadRecord {
    serde_json::from_value(json!({"id": Uuid::new_v4(), "url":"https://example.test/file?signature=private-token", "fileName":"file.bin", "destination":destination,
        "status":"merging", "totalBytes":7, "downloadedBytes":7, "speedBps":0, "etaSeconds":null, "connections":1, "error":null,
        "createdAt":Utc::now(), "finishedAt":null})).unwrap()
}

#[test]
fn finalizing_http_releases_only_its_transfer_slot() {
    let mut item = record(Path::new("owned.bin"));
    for status in [
        DownloadStatus::Connecting,
        DownloadStatus::Downloading,
        DownloadStatus::Stalled,
    ] {
        item.status = status;
        assert!(record_uses_transfer_slot(&item));
    }
    for status in [DownloadStatus::Merging, DownloadStatus::Completed] {
        item.status = status;
        assert!(!record_uses_transfer_slot(&item));
        item.torrent = Some(crate::torrent::TorrentSummary::default());
        assert!(record_uses_transfer_slot(&item));
        item.torrent = None;
    }
}

#[test]
fn only_strong_etags_or_dates_a_minute_older_than_the_response_authorize_resume() {
    const MODIFIED: &str = "Mon, 12 Oct 2026 12:00:00 GMT";
    let headers = |modified: Option<&str>, date: Option<&str>, etag: Option<&str>| {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (header::LAST_MODIFIED, modified),
            (header::DATE, date),
            (header::ETAG, etag),
        ] {
            if let Some(value) = value {
                headers.insert(name, value.parse().unwrap());
            }
        }
        headers
    };
    // RFC 9110 §8.8.2.2 / Chrome HasStrongValidators: Date - Last-Modified >= 60 s.
    let old = headers(Some(MODIFIED), Some("Mon, 12 Oct 2026 12:01:00 GMT"), None);
    assert_eq!(representation_validator(&old), Some(MODIFIED.into()));
    for (date, reason) in [
        (
            Some("Mon, 12 Oct 2026 12:00:59 GMT"),
            "changed within a minute",
        ),
        (
            Some("Mon, 12 Oct 2026 11:59:00 GMT"),
            "modified after the response",
        ),
        (None, "no Date to compare"),
        (Some("not a date"), "malformed Date"),
    ] {
        assert!(
            representation_validator(&headers(Some(MODIFIED), date, None)).is_none(),
            "{reason}"
        );
    }
    // A weak or malformed ETag falls back to the date rule, as in Chrome.
    for value in ["W/\"v1\"", "not-quoted", "\"contains space\"", "\"a\"b\""] {
        let date = Some("Mon, 12 Oct 2026 12:10:00 GMT");
        assert!(
            representation_validator(&headers(None, date, Some(value))).is_none(),
            "{value}"
        );
        assert_eq!(
            representation_validator(&headers(Some(MODIFIED), date, Some(value))),
            Some(MODIFIED.into()),
            "{value}"
        );
    }
    for value in ["\"v1\"", "\"\""] {
        let strong = headers(
            Some(MODIFIED),
            Some("Mon, 12 Oct 2026 12:10:00 GMT"),
            Some(value),
        );
        assert_eq!(representation_validator(&strong), Some(value.into()));
    }
}

#[test]
fn date_validators_compare_like_with_like_and_never_become_if_range() {
    let modified: Validator = "Mon, 12 Oct 2026 12:00:00 GMT".into();
    assert_eq!(modified.if_range(), None);
    let mut same = HeaderMap::new();
    // Equal instants match even when an edge formats the date differently.
    same.insert(
        header::LAST_MODIFIED,
        "Mon, 12 Oct 2026 12:00:00 +0000".parse().unwrap(),
    );
    same.insert(header::ETAG, "\"edge-added\"".parse().unwrap());
    assert!(modified.matches(&same));
    let mut changed = HeaderMap::new();
    changed.insert(
        header::LAST_MODIFIED,
        "Mon, 12 Oct 2026 12:00:01 GMT".parse().unwrap(),
    );
    assert!(!modified.matches(&changed));
    assert!(!modified.matches(&HeaderMap::new()));

    let tag: Validator = "\"v1\"".into();
    assert_eq!(tag.if_range(), Some("\"v1\""));
    assert!(
        !tag.matches(&same),
        "a different ETag is a different representation"
    );
    assert!(
        !tag.matches(&changed),
        "a date cannot stand in for a missing ETag"
    );
}

#[test]
fn structural_events_drop_old_progress_and_reject_late_snapshots() {
    let mut events = ProgressEvents::default();
    let mut item = record(Path::new("file.bin"));
    item.status = DownloadStatus::Downloading;
    events.structural(&item);
    events.progress(&item);
    assert_eq!(events.dirty.len(), 1);
    for status in [
        DownloadStatus::Paused,
        DownloadStatus::Completed,
        DownloadStatus::Cancelled,
    ] {
        let mut structural = item.clone();
        structural.status = status;
        events.structural(&structural);
        events.progress(&item);
        assert!(
            events.dirty.is_empty(),
            "Late Downloading events cannot regress status"
        );
    }
    let public = item.public_view();
    assert!(!public.url.contains("private-token"));
}

#[test]
fn integrity_and_authentication_failures_never_retry() {
    for error in [
        EngineError::Http(StatusCode::FORBIDDEN),
        EngineError::Message("SHA-256 checksum mismatch".into()),
        EngineError::Message("File changed while downloading".into()),
        EngineError::RangeUnsupported,
    ] {
        assert!(!failure_category(&error).1);
    }
    assert!(failure_category(&EngineError::Incomplete).1);
    assert!(failure_category(&EngineError::Http(StatusCode::SERVICE_UNAVAILABLE)).1);
}

#[tokio::test]
async fn publication_crash_stages_reconcile_exactly_one_file_and_reject_foreign_occupants() {
    // Twenty crash fixtures cover legacy names and names retaining the file type.
    for repetition in 0..5 {
        for stage in 0..4 {
            let root = std::env::temp_dir().join(format!("fetchrail-publish-{}", Uuid::new_v4()));
            let name = if repetition == 4 && stage == 0 {
                format!("{}.bin", "a".repeat(150))
            } else {
                "file.bin".into()
            };
            let output = root.join(&name);
            let mut saved = record(&output);
            saved.file_name = name.clone();
            let suffix = if repetition % 2 == 0 {
                ".fetchrail-part".to_owned()
            } else {
                private_assembly_suffix(&saved.file_name)
            };
            let temp = root.join(format!(".{name}.{}.{}{suffix}", saved.id, Uuid::new_v4()));
            let part_dir = root.join("parts").join(saved.id.to_string());
            fs::create_dir_all(&part_dir).await.unwrap();
            fs::write(part_dir.join("transfer.json"), b"manifest")
                .await
                .unwrap();
            fs::write(&temp, b"payload").await.unwrap();
            let (identity, total, sha256) =
                file_fingerprint(&temp, &CancellationToken::new()).unwrap();
            let mut journal = PublicationJournal {
                version: 1,
                id: saved.id,
                destination: output.clone(),
                total,
                manifest_sha256: format!("{:x}", Sha256::digest(b"manifest")),
                sha256,
                range_sha256: Vec::new(),
                identity,
                published: false,
            };
            write_json_atomic(
                &part_dir.join("merge.json"),
                &MergeCheckpoint {
                    file_name: temp.file_name().unwrap().to_str().unwrap().into(),
                    total,
                    fingerprint: journal.manifest_sha256.clone(),
                    expected_sha256: saved.expected_sha256.clone(),
                    identity: None,
                },
            )
            .await
            .unwrap();
            write_json_atomic(&part_dir.join("publication.json"), &journal)
                .await
                .unwrap();
            if stage > 0 {
                crate::platform::publish_noreplace(&temp, &output).unwrap();
            }
            if stage > 1 {
                journal.published = true;
                write_json_atomic(&part_dir.join("publication.json"), &journal)
                    .await
                    .unwrap();
            }
            if stage > 2 {
                saved.status = DownloadStatus::Completed;
            }
            assert_eq!(
                recover_publication(&part_dir, &mut saved).await.unwrap(),
                true
            );
            if stage > 0 {
                assert_eq!(saved.status, DownloadStatus::Completed);
                assert_eq!(fs::read(&output).await.unwrap(), b"payload");
                assert!(!temp.exists());
                // Identical bytes at a different file identity are still foreign.
                let foreign = root.join("foreign");
                fs::write(&foreign, b"payload").await.unwrap();
                fs::remove_file(&output).await.unwrap();
                fs::rename(&foreign, &output).await.unwrap();
                assert!(recover_publication(&part_dir, &mut saved).await.is_err());
                assert_eq!(fs::read(&output).await.unwrap(), b"payload");
            }
            fs::remove_dir_all(root).await.unwrap();
        }
    }
}

#[tokio::test]
async fn shared_range_commitments_recover_without_an_initial_full_file_digest() {
    use std::io::{Seek, SeekFrom};

    let root = std::env::temp_dir().join(format!("fetchrail-range-journal-{}", Uuid::new_v4()));
    let destination = root.join("file.bin");
    let mut saved = record(&destination);
    let parts = root.join("parts").join(saved.id.to_string());
    fs::create_dir_all(&parts).await.unwrap();
    let data = (0..64 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let total = data.len() as u64;
    let ranges = split_ranges(total, 4);
    let manifest = PartManifest {
        total_bytes: Some(total),
        ranges: ranges.clone(),
        validator: Some("\"checked-representation\"".into()),
        version: 1,
        final_url_sha256: Some("0".repeat(64)),
        accepts_ranges: true,
        shared_staging: true,
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    fs::write(parts.join("transfer.json"), &manifest_bytes)
        .await
        .unwrap();
    let stage = parts.join("0.part");
    fs::write(&stage, &data).await.unwrap();
    for (index, range) in ranges.iter().enumerate() {
        let slice = &data[range.start as usize..=range.end as usize];
        write_json_atomic(
            &parts.join(format!("{index}.progress.json")),
            &PartCheckpoint {
                bytes: range.len(),
                sha256: format!("{:x}", Sha256::digest(slice)),
            },
        )
        .await
        .unwrap();
    }
    let hashes = completed_shared_hashes(&parts, total)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hashes.len(), 4);
    let temp = root.join(format!(
        ".file.bin.{}.{}.fetchrail-part",
        saved.id,
        Uuid::new_v4()
    ));
    std::fs::hard_link(&stage, &temp).unwrap();
    let (identity, bytes, _) = open_publication_file(&temp).unwrap();
    assert_eq!(bytes, total);
    assert_eq!(open_publication_file(&stage).unwrap().0, identity);
    let journal = PublicationJournal {
        version: 2,
        id: saved.id,
        destination: destination.clone(),
        total,
        manifest_sha256: format!("{:x}", Sha256::digest(&manifest_bytes)),
        sha256: String::new(),
        range_sha256: hashes,
        identity,
        published: false,
    };
    // A freshly synced cross-volume copy can carry the same commitments,
    // even though its file identity differs from the private source.
    let copied = root.join("separate-copy.fetchrail-part");
    assert_eq!(fs::copy(&stage, &copied).await.unwrap(), total);
    let (copy_identity, copy_len, _) = open_publication_file(&copied).unwrap();
    assert_eq!(copy_len, total);
    assert_ne!(copy_identity, journal.identity);
    let copied_journal = PublicationJournal {
        identity: copy_identity,
        ..journal.clone()
    };
    assert!(journal_file_matches(&copied, &copied_journal, &manifest_bytes, None).unwrap());
    let mut damaged_copy = std::fs::OpenOptions::new()
        .write(true)
        .open(&copied)
        .unwrap();
    damaged_copy.seek(SeekFrom::Start(total / 3)).unwrap();
    damaged_copy.write_all(b"damage").unwrap();
    damaged_copy.sync_all().unwrap();
    drop(damaged_copy);
    assert!(!journal_file_matches(&copied, &copied_journal, &manifest_bytes, None).unwrap());
    fs::remove_file(copied).await.unwrap();
    assert!(journal_file_matches(&temp, &journal, &manifest_bytes, None).unwrap());
    assert!(
        !journal_file_matches(&temp, &journal, &manifest_bytes, Some(&"0".repeat(64))).unwrap()
    );
    write_json_atomic(
        &parts.join("merge.json"),
        &MergeCheckpoint {
            file_name: temp.file_name().unwrap().to_str().unwrap().into(),
            total,
            fingerprint: journal.manifest_sha256.clone(),
            expected_sha256: None,
            identity: None,
        },
    )
    .await
    .unwrap();
    write_json_atomic(&parts.join("publication.json"), &journal)
        .await
        .unwrap();
    assert!(recover_publication(&parts, &mut saved).await.unwrap());
    assert_eq!(saved.status, DownloadStatus::Completed);
    assert_eq!(fs::read(&destination).await.unwrap(), data);

    // An in-place modification keeps the same file identity and length. The
    // persisted segment hashes must still reject it on the next recovery.
    let mut changed = std::fs::OpenOptions::new()
        .write(true)
        .open(&destination)
        .unwrap();
    changed.seek(SeekFrom::Start(total / 2)).unwrap();
    changed.write_all(b"corrupted").unwrap();
    changed.sync_all().unwrap();
    drop(changed);
    assert!(recover_publication(&parts, &mut saved).await.is_err());
    fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn independent_parallel_range_handles_reject_truncation_and_mutation() {
    use std::io::{Seek, SeekFrom};

    let root = std::env::temp_dir().join(format!("fetchrail-parallel-sha-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("staged.bin");
    let bytes = (0..1024 * 1024)
        .map(|i| (i / (64 * 1024)) as u8)
        .collect::<Vec<_>>();
    std::fs::write(&path, &bytes).unwrap();
    let ranges = split_ranges(bytes.len() as u64, 16);
    let hashes = ranges
        .iter()
        .map(|range| {
            format!(
                "{:x}",
                Sha256::digest(&bytes[range.start as usize..=range.end as usize])
            )
        })
        .collect::<Vec<_>>();
    let cancel = CancellationToken::new();
    let (identity, _, mut file) =
        open_publication_file_with_access(&path, PublicationAccess::Publish).unwrap();
    assert!(range_hashes_match(
        file.try_clone().unwrap(),
        &path,
        &identity,
        &ranges,
        &hashes,
        &cancel,
        1
    )
    .unwrap());
    file.seek(SeekFrom::Start(31)).unwrap();
    assert!(range_hashes_match(
        file.try_clone().unwrap(),
        &path,
        &identity,
        &ranges,
        &hashes,
        &cancel,
        8
    )
    .unwrap());
    assert_eq!(
        file.stream_position().unwrap(),
        31,
        "Parallel readers must have their own Windows file objects and cursors"
    );
    cancel.cancel();
    assert!(range_hashes_match(
        file.try_clone().unwrap(),
        &path,
        &identity,
        &ranges,
        &hashes,
        &cancel,
        4
    )
    .is_err());
    drop(file);

    let mut changed = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    changed
        .seek(SeekFrom::Start(ranges[8].start + 123))
        .unwrap();
    changed.write_all(b"tampered").unwrap();
    changed.sync_all().unwrap();
    drop(changed);
    let (identity, _, file) =
        open_publication_file_with_access(&path, PublicationAccess::Publish).unwrap();
    assert!(!range_hashes_match(
        file,
        &path,
        &identity,
        &ranges,
        &hashes,
        &CancellationToken::new(),
        4
    )
    .unwrap());
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(128 * 1024)
        .unwrap();
    let (identity, _, file) =
        open_publication_file_with_access(&path, PublicationAccess::Publish).unwrap();
    assert!(!range_hashes_match(
        file,
        &path,
        &identity,
        &ranges,
        &hashes,
        &CancellationToken::new(),
        4
    )
    .unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn protected_verification_worker_limit_scales_without_unbounded_buffers() {
    const MIB: u64 = 1024 * 1024;
    assert_eq!(postscan_verification_workers(3 * MIB, 16), 1);
    assert_eq!(postscan_verification_workers(4 * MIB, 16), 4);
    assert_eq!(postscan_verification_workers(31 * MIB, 16), 4);
    assert_eq!(postscan_verification_workers(32 * MIB, 16), 8);
    assert_eq!(postscan_verification_workers(127 * MIB, 16), 8);
    assert_eq!(postscan_verification_workers(128 * MIB, 16), 16);
    assert_eq!(postscan_verification_workers(1024 * MIB, 16), 16);
    assert_eq!(postscan_verification_workers(20 * 1024 * MIB, 32), 16);
    assert_eq!(postscan_verification_workers(20 * 1024 * MIB, 6), 6);
    assert_eq!(postscan_verification_workers(20 * 1024 * MIB, 0), 1);
}

#[test]
#[ignore = "local-only postscan hashing benchmark; not part of routine tests"]
fn benchmark_protected_range_hashes_serial_and_parallel() {
    let scratch = std::env::var_os("FETCHRAIL_SHA_BENCH_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    assert!(scratch.is_dir(), "Benchmark scratch directory must exist");
    let root = scratch.join(format!("fetchrail-sha-bench-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("synthetic-staging.bin");
    let repeats = std::env::var("FETCHRAIL_SHA_BENCH_REPEATS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| [32, 64, 128].contains(count))
        .unwrap_or(32);
    let payload = (0..8 * 1024 * 1024)
        .map(|i| (i / 4096) as u8)
        .collect::<Vec<_>>();
    let mut output = std::fs::File::create(&path).unwrap();
    for _ in 0..repeats {
        output.write_all(&payload).unwrap();
    }
    output.sync_all().unwrap();
    drop(output);
    let mut hasher = Sha256::new();
    for _ in 0..(repeats / 16) {
        hasher.update(&payload);
    }
    let expected = format!("{:x}", hasher.finalize());
    let (identity, total, protected) =
        open_publication_file_with_access(&path, PublicationAccess::Publish).unwrap();
    let ranges = split_ranges(total, 16);
    let hashes = vec![expected; 16];
    let mut times = Vec::new();
    let worker_plan = std::env::var("FETCHRAIL_SHA_BENCH_WORKERS")
        .ok()
        .and_then(|value| {
            value
                .split(',')
                .map(str::parse::<usize>)
                .collect::<Result<Vec<_>, _>>()
                .ok()
        })
        .filter(|workers| {
            !workers.is_empty()
                && workers.len() <= 12
                && workers.iter().all(|&worker| (1..=16).contains(&worker))
        })
        .unwrap_or_else(|| vec![1, 4, 8, 6, 8, 4, 1]);
    for workers in worker_plan {
        let started = Instant::now();
        assert!(range_hashes_match(
            protected.try_clone().unwrap(),
            &path,
            &identity,
            &ranges,
            &hashes,
            &CancellationToken::new(),
            workers
        )
        .unwrap());
        times.push((workers, started.elapsed().as_millis()));
    }
    println!(
        "Protected {}MiB range SHA-256 [workers, elapsed_ms] = {times:?}",
        repeats * 8
    );
    drop(protected);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(all(windows, feature = "test-tools"))]
#[tokio::test]
#[ignore = "opt-in isolated synthetic Windows attachment and publish timing; never user files"]
async fn benchmark_synthetic_windows_attachment_and_publish() {
    use std::io::Write;
    // This diagnostic intentionally tests the exact Windows APIs used in a
    // publication, not actual source data. Use a brand-new, private test file;
    // never invoke this test on an existing download or user-supplied path.
    let scratch = PathBuf::from(
        std::env::var_os("FETCHRAIL_SCAN_BENCH_ROOT")
            .expect("Set FETCHRAIL_SCAN_BENCH_ROOT to an existing isolated scratch directory"),
    );
    assert!(
        scratch.is_absolute(),
        "Synthetic scratch path must be absolute"
    );
    assert!(
        scratch.is_dir(),
        "Isolated scan benchmark directory must exist"
    );
    for ancestor in scratch.ancestors() {
        use std::os::windows::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(ancestor).unwrap();
        assert_eq!(
            metadata.file_attributes() & 0x400,
            0,
            "Synthetic scratch path must not contain reparse points"
        );
    }
    let gib = std::env::var("FETCHRAIL_SCAN_BENCH_GIB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|size| [1, 4, 20].contains(size))
        .expect("Set FETCHRAIL_SCAN_BENCH_GIB to 1, 4, or 20");
    let root = scratch.join(format!("fetchrail-synthetic-scan-{}", Uuid::new_v4()));
    let length = gib * 1024 * 1024 * 1024;
    let available = crate::platform::available_space(&scratch).unwrap();
    assert!(
        available >= length + 4 * 1024 * 1024 * 1024,
        "Insufficient free space for isolated synthetic benchmark"
    );
    std::fs::create_dir(&root).unwrap();
    struct OwnedFixtureDir(PathBuf);
    impl Drop for OwnedFixtureDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _owned_cleanup = OwnedFixtureDir(root.clone());
    let staging = root.join(".fetchrail-owned-synthetic.fetchrail-part");
    let extension = if std::env::var("FETCHRAIL_SCAN_BENCH_EXTENSION").as_deref() == Ok("bin") {
        "bin"
    } else {
        "rar"
    };
    let filename = format!("fetchrail-owned-synthetic.{extension}");
    let target = root.join(&filename);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
        .unwrap();
    let populated = std::env::var("FETCHRAIL_SCAN_BENCH_POPULATE").as_deref() == Ok("1");
    let internet_source = std::env::var("FETCHRAIL_SCAN_BENCH_SOURCE").as_deref() == Ok("internet");
    let populate_started = Instant::now();
    if populated {
        let mut buffer = vec![0u8; 8 * 1024 * 1024];
        let mut x = 0x9e37_79b9_u32;
        for byte in &mut buffer {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *byte = x as u8;
        }
        for _ in 0..length / buffer.len() as u64 {
            file.write_all(&buffer).unwrap();
        }
        assert_eq!(file.metadata().unwrap().len(), length);
    } else {
        file.set_len(length).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    let populate_ms = populate_started.elapsed().as_millis();

    let trace = std::sync::Arc::new(trace::Trace::default());
    let scan_started = Instant::now();
    let source = if internet_source {
        // Source metadata only. This test never performs an HTTP request.
        format!("https://example.com/{filename}")
    } else {
        format!("http://127.0.0.1/{filename}")
    };
    crate::platform::mark_download(
        &staging,
        &source,
        &filename,
        true,
        &CancellationToken::new(),
        None,
        Some(trace.clone()),
    )
    .await
    .unwrap();
    let attachment_ms = scan_started.elapsed().as_millis();
    let (_, actual, protected) =
        open_publication_file_with_access(&staging, PublicationAccess::Publish).unwrap();
    assert_eq!(
        actual, length,
        "Synthetic file was changed by attachment policy"
    );
    let publish_started = Instant::now();
    crate::platform::publish_verified_noreplace(
        &protected,
        &staging,
        &target,
        None,
        Some(trace.as_ref()),
    )
    .unwrap();
    let publish_ms = publish_started.elapsed().as_millis();
    let spans = trace.snapshot();
    assert_eq!(spans["spans"]["attachmentSave"]["calls"], 1);
    assert_eq!(spans["spans"]["publishRename"]["calls"], 1);
    let save_ms = spans["spans"]["attachmentSave"]["totalMs"]
        .as_f64()
        .unwrap();
    let rename_ms = spans["spans"]["publishRename"]["totalMs"].as_f64().unwrap();
    assert_eq!(std::fs::metadata(&target).unwrap().len(), length);
    assert!(!staging.exists(), "Rename left its temporary file behind");
    println!(
        "Synthetic {}GiB extension={} populated={} Internet-source={} create+sync={}ms, COM Save={:.3}ms (wrapper={}ms), no-clobber rename={:.3}ms (wrapper={}ms); no scanner attribution",
        gib, extension, populated, internet_source, populate_ms, save_ms, attachment_ms, rename_ms, publish_ms
    );
    drop(protected);
}

#[cfg(windows)]
#[tokio::test]
async fn optional_attachment_check_still_marks_internet_origin() {
    let root = std::env::temp_dir().join(format!("fetchrail-origin-test-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).await.unwrap();
    let path = root.join("safe-test.bin");
    fs::write(&path, b"verified payload").await.unwrap();
    crate::platform::mark_download(
        &path,
        "https://example.com/safe-test.bin",
        "safe-test.bin",
        false,
        &CancellationToken::new(),
        None,
        #[cfg(feature = "test-tools")]
        None,
    )
    .await
    .unwrap();
    assert_eq!(fs::read(&path).await.unwrap(), b"verified payload");
    let origin = fs::read_to_string(format!("{}:Zone.Identifier", path.display()))
        .await
        .unwrap();
    assert!(origin.contains("ZoneId=3"));
    assert!(origin.contains("HostUrl=https://example.com/safe-test.bin"));
    fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn post_attachment_verification_rejects_mutations_and_keeps_provenance() {
    use std::io::{Seek, SeekFrom};
    for whole_hash in [false, true] {
        for copied in [false, true] {
            for outcome in [
                "unchanged",
                "same-size",
                "truncate",
                "delete",
                "replace",
                "ads",
                "fail",
            ] {
                let root = std::env::temp_dir().join(format!("fetchrail-scan-{}", Uuid::new_v4()));
                fs::create_dir_all(&root).await.unwrap();
                let stage = root.join("0.part");
                let temp = root.join("scanned.part");
                let output = root.join("published-Ω-file.bin");
                let data = (0..64 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
                fs::write(&stage, &data).await.unwrap();
                if copied {
                    fs::copy(&stage, &temp).await.unwrap();
                } else {
                    std::fs::hard_link(&stage, &temp).unwrap();
                }
                let total = data.len() as u64;
                let ranges = split_ranges(total, 4);
                let manifest = PartManifest {
                    total_bytes: Some(total),
                    ranges: ranges.clone(),
                    validator: Some("\"source\"".into()),
                    version: 1,
                    final_url_sha256: Some("0".repeat(64)),
                    accepts_ranges: true,
                    shared_staging: true,
                };
                let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
                let hashes = ranges
                    .iter()
                    .map(|range| {
                        format!(
                            "{:x}",
                            Sha256::digest(&data[range.start as usize..=range.end as usize])
                        )
                    })
                    .collect::<Vec<_>>();
                let identity = open_publication_file(&temp).unwrap().0;
                // The controlled scanner runs before the same verifier used by real publication.
                let scan = (|| -> std::io::Result<()> {
                    match outcome {
                        "same-size" => {
                            let mut file = std::fs::OpenOptions::new().write(true).open(&temp)?;
                            file.seek(SeekFrom::Start(total / 2))?;
                            file.write_all(b"changed bytes")?;
                            file.sync_all()?;
                            drop(file);
                            let (after_identity, after_len, _) = open_publication_file(&temp)?;
                            assert_eq!(after_identity, identity);
                            assert_eq!(after_len, total);
                        }
                        "truncate" => std::fs::OpenOptions::new()
                            .write(true)
                            .open(&temp)?
                            .set_len(total / 2)?,
                        "delete" => std::fs::remove_file(&temp)?,
                        "replace" => {
                            let replacement = root.join("replacement");
                            std::fs::write(&replacement, &data)?;
                            std::fs::remove_file(&temp)?;
                            std::fs::rename(replacement, &temp)?;
                        }
                        "ads" => {
                            #[cfg(windows)]
                            {
                                let mut ads = temp.as_os_str().to_os_string();
                                ads.push(":Zone.Identifier");
                                std::fs::write(ads, b"[ZoneTransfer]\r\nZoneId=3\r\n")?;
                            }
                        }
                        "fail" => return Err(std::io::ErrorKind::PermissionDenied.into()),
                        _ => {}
                    }
                    Ok(())
                })();
                let result = scan.map_err(EngineError::from).and_then(|()| {
                    verify_scanned_publication(
                        &temp,
                        &identity,
                        total,
                        &manifest_bytes,
                        (!whole_hash).then_some(hashes),
                        whole_hash
                            .then(|| format!("{:x}", Sha256::digest(&data)))
                            .as_deref(),
                        &CancellationToken::new(),
                    )
                });
                if matches!(outcome, "unchanged" | "ads") {
                    let verified = result.unwrap();
                    #[cfg(windows)]
                    assert!(
                        std::fs::OpenOptions::new().write(true).open(&temp).is_err(),
                        "A verified file stays protected until catalog acknowledgement"
                    );
                    #[cfg(windows)]
                    assert!(
                        std::fs::rename(&temp, root.join("swapped-name")).is_err(),
                        "A verifier must prevent deletion/replacement through another handle"
                    );
                    fs::write(&output, b"foreign output").await.unwrap();
                    assert!(crate::platform::publish_verified_noreplace(
                        &verified.file,
                        &temp,
                        &output,
                        None,
                        #[cfg(feature = "test-tools")]
                        None,
                    )
                    .is_err());
                    assert_eq!(fs::read(&output).await.unwrap(), b"foreign output");
                    fs::remove_file(&output).await.unwrap();
                    crate::platform::publish_verified_noreplace(
                        &verified.file,
                        &temp,
                        &output,
                        None,
                        #[cfg(feature = "test-tools")]
                        None,
                    )
                    .unwrap();
                    assert_eq!(fs::read(&output).await.unwrap(), data);
                    #[cfg(windows)]
                    if outcome == "ads" {
                        let mut ads = output.as_os_str().to_os_string();
                        ads.push(":Zone.Identifier");
                        assert!(std::fs::read(ads)
                            .unwrap()
                            .windows(8)
                            .any(|v| v == b"ZoneId=3"));
                    }
                    drop(verified);
                } else {
                    assert!(result.is_err(), "{outcome}, copied={copied}");
                    assert!(
                        !output.exists(),
                        "Changed or rejected files cannot be published"
                    );
                }
                assert!(
                    stage.exists(),
                    "A failed scan must preserve owned staging for recovery"
                );
                if copied {
                    assert_eq!(fs::read(stage).await.unwrap(), data);
                }
                fs::remove_dir_all(root).await.unwrap();
            }
        }
    }
}

#[test]
fn grouped_progress_preserves_bytes_and_does_not_equate_sections_with_connections() {
    let parts = (0..512)
        .map(|index| SegmentProgress {
            start: index * 1024,
            length: Some(1024),
            downloaded_bytes: index,
            speed_bps: if index < 16 { 1000 } else { 0 },
            active: index < 16,
            waiting: index >= 16,
        })
        .collect::<Vec<_>>();
    let downloaded = parts.iter().map(|part| part.downloaded_bytes).sum::<u64>();
    let grouped = compact_segments(parts);
    assert_eq!(grouped.len(), 32);
    assert_eq!(
        grouped
            .iter()
            .map(|part| part.downloaded_bytes)
            .sum::<u64>(),
        downloaded
    );
    assert_eq!(
        grouped.iter().map(|part| part.speed_bps).sum::<u64>(),
        16000
    );
    assert_eq!(
        grouped.iter().map(|part| part.length.unwrap()).sum::<u64>(),
        512 * 1024
    );
    assert_eq!(grouped.iter().filter(|part| part.active).count(), 1);
    assert_eq!(
        grouped.last().unwrap().start + grouped.last().unwrap().length.unwrap(),
        512 * 1024
    );
}

#[tokio::test]
async fn startup_gc_only_removes_owned_orphans_and_preserves_committed_or_unmarked_files() {
    let root = std::env::temp_dir().join(format!("fetchrail-gc-{}", Uuid::new_v4()));
    fs::create_dir_all(root.join("torrents")).await.unwrap();
    let committed = Uuid::new_v4();
    let orphan = Uuid::new_v4();
    let unmarked = Uuid::new_v4();
    fs::write(
        root.join("torrents").join(format!("{committed}.torrent")),
        b"keep",
    )
    .await
    .unwrap();
    fs::write(
        root.join("torrents").join(format!("{orphan}.torrent")),
        b"orphan",
    )
    .await
    .unwrap();
    fs::write(root.join("torrents").join("user.torrent"), b"user")
        .await
        .unwrap();
    let stage = root.join("torrent-imports").join(orphan.to_string());
    fs::create_dir_all(&stage).await.unwrap();
    write_json_atomic(&stage.join("owner.json"), &orphan)
        .await
        .unwrap();
    let unmarked_stage = root.join("torrent-imports").join(unmarked.to_string());
    fs::create_dir_all(&unmarked_stage).await.unwrap();
    gc_torrent_orphans(&root, &HashSet::from([committed]))
        .await
        .unwrap();
    assert!(root
        .join("torrents")
        .join(format!("{committed}.torrent"))
        .exists());
    assert!(!root
        .join("torrents")
        .join(format!("{orphan}.torrent"))
        .exists());
    assert!(root.join("torrents").join("user.torrent").exists());
    assert!(!stage.exists());
    assert!(unmarked_stage.exists());
    fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn manifest_scopes_resume_to_exact_url_without_persisting_signed_query_secrets() {
    let root = std::env::temp_dir().join(format!("fetchrail-url-scope-{}", Uuid::new_v4()));
    let mut probe = ProbeResult {
        total_bytes: Some(10),
        accepts_ranges: true,
        suggested_file_name: None,
        validator: Some("\"same-etag\"".into()),
        final_url: Some(Url::parse("https://example.test/file?signature=private-token").unwrap()),
    };
    let ranges = split_ranges(10, 1);
    prepare_parts(&root, &probe, &ranges).await.unwrap();
    let saved = fs::read_to_string(root.join("transfer.json"))
        .await
        .unwrap();
    assert!(!saved.contains("private-token"));
    assert!(!saved.contains("signature="));
    fs::write(root.join("0.part"), b"partial").await.unwrap();
    probe.final_url = Some(Url::parse("https://other.test/file?signature=other").unwrap());
    prepare_parts(&root, &probe, &ranges).await.unwrap();
    assert!(
        !root.join("0.part").exists(),
        "A same ETag on a different URL cannot authorize reuse"
    );
    fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn trusted_checksum_rebinds_only_verified_staging_to_replacement_url() {
    use std::io::Write;

    let root = std::env::temp_dir().join(format!("fetchrail-trusted-rebind-{}", Uuid::new_v4()));
    let total = 9 * 1024 * 1024;
    let ranges = split_ranges(total, 2);
    let old_probe = ProbeResult {
        total_bytes: Some(total),
        accepts_ranges: true,
        suggested_file_name: None,
        validator: Some("\"old-resource\"".into()),
        final_url: Some(Url::parse("https://old.example.test/file?signature=private").unwrap()),
    };
    prepare_parts(&root, &old_probe, &ranges).await.unwrap();
    let shared = root.join("0.part");
    let prefix = vec![42u8; 64 * 1024];
    let mut stage = std::fs::OpenOptions::new()
        .write(true)
        .open(&shared)
        .unwrap();
    stage.write_all(&prefix).unwrap();
    stage.sync_all().unwrap();
    drop(stage);
    write_json_atomic(
        &root.join("0.progress.json"),
        &PartCheckpoint {
            bytes: prefix.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&prefix)),
        },
    )
    .await
    .unwrap();
    let new_probe = ProbeResult {
        total_bytes: Some(total),
        accepts_ranges: true,
        suggested_file_name: None,
        validator: Some("\"new-resource\"".into()),
        final_url: Some(
            Url::parse("https://mirror.example.test/file?signature=new-private").unwrap(),
        ),
    };
    let trusted = "e".repeat(64);
    assert_eq!(
        rebind_trusted_source_parts(&root, &new_probe, None)
            .await
            .unwrap(),
        None
    );
    let wrong_size = ProbeResult {
        total_bytes: Some(total + 1),
        ..new_probe.clone()
    };
    assert_eq!(
        rebind_trusted_source_parts(&root, &wrong_size, Some(&trusted))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        rebind_trusted_source_parts(&root, &new_probe, Some(&trusted))
            .await
            .unwrap(),
        Some(prefix.len() as u64)
    );
    prepare_parts(&root, &new_probe, &ranges).await.unwrap();
    assert_eq!(fs::metadata(&shared).await.unwrap().len(), total);
    assert_eq!(
        part_checkpoint(&root, 0, ranges[0].len())
            .await
            .unwrap()
            .unwrap()
            .bytes,
        prefix.len() as u64
    );
    let raw = fs::read_to_string(root.join("transfer.json"))
        .await
        .unwrap();
    assert!(!raw.contains("new-private"));
    assert!(!raw.contains("signature="));
    let rebound: PartManifest = serde_json::from_str(&raw).unwrap();
    assert_eq!(rebound.validator, new_probe.validator);
    assert_eq!(rebound.ranges, ranges);
    assert_eq!(
        rebound.final_url_sha256,
        Some(format!(
            "{:x}",
            Sha256::digest(new_probe.final_url.unwrap().as_str().as_bytes())
        ))
    );
    // A damaged checkpoint must not be carried to yet another source, even
    // when its reported length and ETag match.
    let mut stage = std::fs::OpenOptions::new()
        .write(true)
        .open(&shared)
        .unwrap();
    stage.write_all(b"damage").unwrap();
    stage.sync_all().unwrap();
    drop(stage);
    assert_eq!(
        rebind_trusted_source_parts(&root, &old_probe, Some(&trusted))
            .await
            .unwrap(),
        None
    );
    fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn publication_child_fault_fixture() {
    let Ok(root) = std::env::var("FETCHRAIL_PUBLICATION_CRASH_ROOT") else {
        return;
    };
    let stage: u8 = std::env::var("FETCHRAIL_PUBLICATION_CRASH_STAGE")
        .unwrap()
        .parse()
        .unwrap();
    let root = PathBuf::from(root);
    assert!(root.is_absolute());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let output = root.join("file.bin");
            let mut saved = record(&output);
            let temporary = root.join(format!(
                ".file.bin.{}.{}.fetchrail-part",
                saved.id,
                Uuid::new_v4()
            ));
            let parts = root.join("parts").join(saved.id.to_string());
            fs::create_dir_all(&parts).await.unwrap();
            fs::write(parts.join("transfer.json"), b"manifest")
                .await
                .unwrap();
            fs::write(&temporary, b"payload").await.unwrap();
            crate::state_store::write(&root.join("catalog.json"), &saved).unwrap();
            let (identity, total, sha256) =
                file_fingerprint(&temporary, &CancellationToken::new()).unwrap();
            let mut journal = PublicationJournal {
                version: 1,
                id: saved.id,
                destination: output.clone(),
                total,
                manifest_sha256: format!("{:x}", Sha256::digest(b"manifest")),
                sha256,
                range_sha256: Vec::new(),
                identity,
                published: false,
            };
            write_json_atomic(
                &parts.join("merge.json"),
                &MergeCheckpoint {
                    file_name: temporary.file_name().unwrap().to_str().unwrap().into(),
                    total,
                    fingerprint: journal.manifest_sha256.clone(),
                    expected_sha256: saved.expected_sha256.clone(),
                    identity: None,
                },
            )
            .await
            .unwrap();
            write_json_atomic(&parts.join("publication.json"), &journal)
                .await
                .unwrap();
            if stage >= 1 {
                crate::platform::publish_noreplace(&temporary, &output).unwrap();
            }
            if stage >= 2 {
                journal.published = true;
                write_json_atomic(&parts.join("publication.json"), &journal)
                    .await
                    .unwrap();
            }
            if stage >= 3 {
                recover_publication(&parts, &mut saved).await.unwrap();
                crate::state_store::write(&root.join("catalog.json"), &saved).unwrap();
            }
        });
    println!("READY_FOR_OWNED_PROCESS_KILL");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}

#[tokio::test]
async fn twenty_process_kills_leave_at_most_one_output_and_recover_durable_completion() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    for _ in 0..5 {
        for stage in 0..4 {
            let root =
                std::env::temp_dir().join(format!("fetchrail-kill-publish-{}", Uuid::new_v4()));
            let mut command = Command::new(std::env::current_exe().unwrap());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x08000000);
            }
            let mut child = command
                .args([
                    "--exact",
                    "engine::audit_tests::publication_child_fault_fixture",
                    "--nocapture",
                ])
                .env("FETCHRAIL_PUBLICATION_CRASH_ROOT", &root)
                .env("FETCHRAIL_PUBLICATION_CRASH_STAGE", stage.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let ready = BufReader::new(child.stdout.take().unwrap())
                .lines()
                .map_while(Result::ok)
                .any(|line| line == "READY_FOR_OWNED_PROCESS_KILL");
            let _ = child.kill();
            child.wait().unwrap();
            assert!(ready, "The owned child must reach the exact crash boundary");
            let mut saved: DownloadRecord =
                crate::state_store::read(&root.join("catalog.json")).unwrap();
            let part_dir = root.join("parts").join(saved.id.to_string());
            assert_eq!(
                recover_publication(&part_dir, &mut saved).await.unwrap(),
                true
            );
            if stage > 0 {
                assert_eq!(saved.status, DownloadStatus::Completed);
                assert_eq!(fs::read(root.join("file.bin")).await.unwrap(), b"payload");
            }
            assert!(!root.join("file (1).bin").exists());
            fs::remove_dir_all(root).await.unwrap();
        }
    }
}

#[tokio::test]
async fn browser_verification_accepts_non_strong_etags_known_sizes_and_streamed_attachments() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(status: &str, headers: &[(&str, &str)], body: &'static [u8]) -> Url {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let header_block = headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect::<String>();
        let status = status.to_owned();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 2048];
            let _ = stream.read(&mut req).await;
            let head = format!("HTTP/1.1 {status}\r\n{header_block}\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(body).await;
        });
        Url::parse(&format!("http://127.0.0.1:{port}/archive.zip")).unwrap()
    }

    let client = download_client_builder().no_proxy().build().unwrap();
    let fetch = |url: Url| {
        let client = client.clone();
        async move {
            send_admitted(
                &client,
                client.get(url).header(ACCEPT_ENCODING, "identity"),
                &CancellationToken::new(),
                None,
                #[cfg(feature = "test-tools")]
                None,
            )
            .await
            .unwrap()
        }
    };
    let health = crate::health::Health::default();

    // 1. Non-strong ETags (unquoted, lowercase w/, quoted with space) matching expected_etag
    // must not falsely fail when Last-Modified or Content-Length is present.
    for tag in ["unquoted-65f3a1", "w/\"weak-lower\"", "\"v1 2026\""] {
        let url = serve_once(
            "200 OK",
            &[
                ("Content-Type", "application/zip"),
                ("Content-Length", "5"),
                ("ETag", tag),
                ("Last-Modified", "Mon, 01 Jan 2024 00:00:00 GMT"),
                ("Date", "Fri, 04 Dec 2026 21:00:00 GMT"),
            ],
            b"hello",
        )
        .await;
        let verified = DownloadManager::verify_browser_response(
            fetch(url).await,
            Some(5),
            Some("application/zip"),
            Some(tag),
            &health,
        )
        .unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert_eq!(verified.probe.total_bytes, Some(5));
        assert!(verified.probe.validator.is_some());
    }

    // Genuine ETag change (even weak or unquoted) is still rejected.
    let changed_weak = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/zip"),
            ("Content-Length", "5"),
            ("ETag", "W/\"v2\""),
        ],
        b"hello",
    )
    .await;
    assert!(DownloadManager::verify_browser_response(
        fetch(changed_weak).await,
        Some(5),
        Some("application/zip"),
        Some("W/\"v1\""),
        &health,
    )
    .is_err());

    // 2. Direct file URL without Content-Disposition or validator, when positive Content-Length
    // matches expected_bytes, is admitted on its single verified stream.
    let direct = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/zip"),
            ("Content-Length", "5"),
            ("ETag", "W/\"nginx-weak\""),
        ],
        b"hello",
    )
    .await;
    let verified = DownloadManager::verify_browser_response(
        fetch(direct).await,
        Some(5),
        Some("application/zip"),
        Some("W/\"nginx-weak\""),
        &health,
    )
    .expect("matching positive byte count without Content-Disposition must be admitted");
    assert!(verified.probe.validator.is_none());
    assert!(!verified.probe.accepts_ranges);

    // 3. Streamed attachment (unknown size, Content-Disposition filename, weak/no ETag) is admitted.
    let streamed = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/zip"),
            (
                "Content-Disposition",
                "attachment; filename=\"repo-main.zip\"",
            ),
            ("Transfer-Encoding", "chunked"),
            ("ETag", "W/\"sha\""),
        ],
        b"5\r\nhello\r\n0\r\n\r\n",
    )
    .await;
    let verified = DownloadManager::verify_browser_response(
        fetch(streamed).await,
        Some(0), // Chromium's older companion forwarded zero for an unknown size.
        Some("application/zip"),
        None,
        &health,
    )
    .expect("streamed Content-Disposition attachment must be admitted");
    assert_eq!(
        verified.probe.suggested_file_name.as_deref(),
        Some("repo-main.zip")
    );
    assert_eq!(verified.probe.total_bytes, None);

    // 4. Unknown-size source with neither validator nor Content-Disposition remains rejected.
    let unverifiable = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/json"),
            ("Transfer-Encoding", "chunked"),
        ],
        b"2\r\n{}\r\n0\r\n\r\n",
    )
    .await;
    assert!(DownloadManager::verify_browser_response(
        fetch(unverifiable).await,
        None,
        Some("application/json"),
        None,
        &health,
    )
    .is_err());

    // 5. Chromium MIME sniffing and alias types match generic/equivalent server types,
    // while HTML-vs-binary or document error walls stay rejected.
    assert!(crate::engine::browser_mime_compatible(
        "application/x-msdownload",
        Some("application/octet-stream")
    ));
    assert!(crate::engine::browser_mime_compatible(
        "application/zip",
        Some("application/x-zip-compressed; charset=utf-8")
    ));
    assert!(crate::engine::browser_mime_compatible(
        "application/x-msdownload",
        None
    ));
    for sniffed in [
        "text/plain",
        "text/csv",
        "application/json",
        "application/xml",
    ] {
        assert!(crate::engine::browser_mime_compatible(sniffed, None));
        assert!(crate::engine::browser_mime_compatible(
            sniffed,
            Some("application/octet-stream")
        ));
    }
    for (left, right) in [
        ("application/x-msi", "application/x-msdownload"),
        ("application/x-ole-storage", "application/x-msi"),
        ("application/x-rar", "application/vnd.rar"),
        ("application/7z", "application/x-7z-compressed"),
        ("application/zip", "application/vnd.android.package-archive"),
        ("application/zip", "application/java-archive"),
        ("application/zip", "application/epub+zip"),
        (
            "application/zip",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
    ] {
        assert!(crate::engine::browser_mime_compatible(left, Some(right)));
        assert!(crate::engine::browser_mime_compatible(right, Some(left)));
    }
    assert!(!crate::engine::browser_mime_compatible(
        "text/html",
        Some("application/octet-stream")
    ));
    assert!(!crate::engine::browser_mime_compatible(
        "application/xhtml+xml",
        None
    ));
    assert!(!crate::engine::browser_mime_compatible(
        "application/zip",
        Some("text/plain")
    ));
    assert!(!crate::engine::browser_mime_compatible(
        "application/zip",
        Some("application/json")
    ));
    assert!(!crate::engine::browser_mime_compatible(
        "application/zip",
        Some("text/html")
    ));

    let headerless_byte_sniffed = serve_once(
        "200 OK",
        &[
            (
                "Content-Disposition",
                "attachment; filename=\"archive.zip\"; filename*=UTF-8''archive.zip",
            ),
            ("ETag", "\"d5dc604259ea41afbdc4b8e4680aee68-3201\""),
            ("Content-Length", "5"),
        ],
        b"ZZZZZ",
    )
    .await;
    let verified_headerless = DownloadManager::verify_browser_response(
        fetch(headerless_byte_sniffed).await,
        Some(5),
        Some("text/plain"),
        None,
        &health,
    )
    .expect("headerless attachment byte-sniffed as text/plain must be admitted");
    assert_eq!(
        verified_headerless.probe.suggested_file_name.as_deref(),
        Some("archive.zip")
    );

    // 6. Content-Disposition: attachment with positive Content-Length and no ETag/expected_bytes
    // is admitted cleanly instead of failing STAGE_UNVERIFIABLE.
    let attachment_no_etag = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/octet-stream"),
            ("Content-Disposition", "attachment; filename=\"setup.exe\""),
            ("Content-Length", "5"),
        ],
        b"hello",
    )
    .await;
    let verified = DownloadManager::verify_browser_response(
        fetch(attachment_no_etag).await,
        None,
        Some("application/x-msdownload"),
        None,
        &health,
    )
    .expect("attachment with known positive length must be admitted even without validators");
    assert_eq!(
        verified.probe.suggested_file_name.as_deref(),
        Some("setup.exe")
    );
    assert_eq!(verified.probe.total_bytes, Some(5));

    // 7. 401/403 verification errors surface actionable STAGE_AUTH_REQUIRED guidance.
    let auth_gated = serve_once("403 Forbidden", &[("Content-Length", "0")], b"").await;
    let err = DownloadManager::verify_browser_response(
        fetch(auth_gated).await,
        None,
        None,
        None,
        &health,
    )
    .err()
    .expect("403 must be rejected");
    assert_eq!(crate::engine::stage_error_code(&err), "STAGE_AUTH_REQUIRED");

    // 8. Matching unquoted/weak ETag on unknown-length response is admitted as single-stream.
    let matching_unquoted = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/zip"),
            ("Transfer-Encoding", "chunked"),
            ("ETag", "3d0aeaa9e232e82bab6640a09591bae3fb76c085"),
        ],
        b"5\r\nhello\r\n0\r\n\r\n",
    )
    .await;
    let verified = DownloadManager::verify_browser_response(
        fetch(matching_unquoted).await,
        None,
        Some("application/zip"),
        Some("3d0aeaa9e232e82bab6640a09591bae3fb76c085"),
        &health,
    )
    .expect("matching unquoted ETag must be admitted on single verified stream");
    assert!(verified.probe.validator.is_none());

    // 9. Content-Disposition: attachment with non-HTML MIME difference is admitted,
    // while HTML error pages remain rejected.
    let attachment_sniff_diff = serve_once(
        "200 OK",
        &[
            ("Content-Type", "application/pdf"),
            ("Content-Disposition", "attachment; filename=\"doc.pdf\""),
            ("Content-Length", "5"),
        ],
        b"%PDF-",
    )
    .await;
    assert!(DownloadManager::verify_browser_response(
        fetch(attachment_sniff_diff).await,
        Some(5),
        Some("text/plain"),
        None,
        &health,
    )
    .is_ok());

    for (left, right) in [
        ("image/jpg", "image/jpeg"),
        ("application/x-pdf", "application/pdf"),
        ("video/x-m4v", "video/mp4"),
        ("audio/x-m4a", "audio/mp4"),
        ("text/javascript", "application/javascript"),
        ("application/x-json", "application/json"),
        ("text/xml", "application/xml"),
        ("text/x-yaml", "text/yaml"),
        ("application/x-csv", "text/csv"),
        (
            "application/x-debian-package",
            "application/vnd.debian.binary-package",
        ),
        ("application/x-redhat-package-manager", "application/x-rpm"),
    ] {
        assert!(crate::engine::browser_mime_compatible(left, Some(right)));
        assert!(crate::engine::browser_mime_compatible(right, Some(left)));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn exclusive_stage_allows_ads_blocks_external_writes_and_detects_scan_mutation() {
    use std::io::{Seek, SeekFrom, Write};
    let root = std::env::temp_dir().join(format!("fetchrail-excl-fast-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let stage = root.join("0.part");
    let linked = root.join("linked.part");
    let data = vec![0x5au8; 1024 * 1024];
    std::fs::write(&stage, &data).unwrap();
    let exclusive = open_exclusive_shared_stage(&stage).expect("exclusive handle on NTFS");
    assert!(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stage)
            .is_err(),
        "External write open must fail while exclusive_stage holds FILE_SHARE_READ"
    );
    std::fs::hard_link(&stage, &linked).unwrap();
    let (expected_id, total, _) = open_publication_file(&linked).unwrap();

    // Arm ScanWatch while exclusive_stage is still open (literal 0 ns handoff gap).
    let (obs_id, obs_bytes, observed) =
        open_publication_file_with_access(&linked, PublicationAccess::Observe).unwrap();
    assert_eq!(obs_id, expected_id);
    assert_eq!(obs_bytes, total);
    let watch = crate::platform::ScanWatch::new(observed).expect("ScanWatch on NTFS");
    drop(exclusive);
    assert!(
        watch.unchanged(),
        "Closing exclusive_stage must not break the armed ScanWatch oplock"
    );

    // ADS write must succeed and leave the ::$DATA oplock unbroken.
    crate::platform::mark_download(
        &linked,
        "https://example.com/archive.bin",
        "archive.bin",
        false,
        &CancellationToken::new(),
        None,
        #[cfg(feature = "test-tools")]
        None,
    )
    .await
    .unwrap();
    let ads = std::fs::read_to_string(format!("{}:Zone.Identifier", linked.display())).unwrap();
    assert!(ads.contains("ZoneId=3"));
    assert!(
        watch.unchanged(),
        "Tagging :Zone.Identifier ADS must not break the ScanWatch oplock"
    );

    let (id, bytes, protected) =
        open_publication_file_with_access(&linked, PublicationAccess::Publish).unwrap();
    assert_eq!(id, expected_id);
    assert_eq!(bytes, total);
    assert!(
        watch.unchanged(),
        "Opening Publish handle must not break the ScanWatch oplock"
    );
    drop(protected);
    drop(watch);

    // Simulate scan mutation under a fresh ScanWatch: oplock must break immediately.
    let (_, _, observed2) =
        open_publication_file_with_access(&linked, PublicationAccess::Observe).unwrap();
    let watch2 = crate::platform::ScanWatch::new(observed2).expect("ScanWatch on NTFS");
    let mut mutator = std::fs::OpenOptions::new()
        .write(true)
        .open(&linked)
        .unwrap();
    mutator.seek(SeekFrom::Start(64)).unwrap();
    mutator.write_all(b"tamper").unwrap();
    drop(mutator);
    assert!(
        !watch2.unchanged(),
        "ScanWatch must detect mutation during scan"
    );
    drop(watch2);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn queued_range_count_caps_requests_at_eight_times_workers() {
    let fifty_gb = 53_415_996_532u64;
    let mib = 1024 * 1024;
    assert_eq!(queued_range_count(fifty_gb, 16, mib), 128);
    assert_eq!(queued_range_count(fifty_gb, 32, mib), 256);
    assert_eq!(queued_range_count(fifty_gb, 1, mib), 1);
    assert_eq!(queued_range_count(512 * mib, 8, mib), 8);
}
