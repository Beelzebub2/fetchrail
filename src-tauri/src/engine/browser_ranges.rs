use super::*;

const PROBE_BUDGET: Duration = Duration::from_secs(2);

/// Browser verification retains the original full GET, including single-use
/// responses. Only replace that stream after a bounded conditional range probe
/// demonstrates the same representation can actually be requested in parts.
pub(super) async fn qualify(
    client: &Client,
    url: &Url,
    task: &DownloadTask,
    cancel: &CancellationToken,
    mut verified: ProbeResult,
) -> EngineResult<ProbeResult> {
    let Some(validator) = verified.validator.as_ref() else {
        return Ok(verified);
    };
    let Some(total) = verified.total_bytes.filter(|&total| total > 1) else {
        return Ok(verified);
    };
    if verified.accepts_ranges || ORIGIN_REQUEST_LIMIT.load(Ordering::Acquire) < 2 {
        return Ok(verified);
    }
    let can_probe = task
        .prefetched
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|(response, _, _)| {
            !response
                .headers()
                .get(header::ACCEPT_RANGES)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
        });
    if !can_probe {
        return Ok(verified);
    }

    let mut request = client
        .get(url.clone())
        .headers(context_headers(task.request_context.as_ref())?)
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, "bytes=0-0");
    if let Some(tag) = validator.if_range() {
        request = request.header(IF_RANGE, tag);
    }
    let qualified = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(EngineError::Cancelled),
        result = tokio::time::timeout(
            PROBE_BUDGET, probe(client, request, task, cancel, &verified, total)
        ) => matches!(result, Ok(true)),
    };
    if qualified {
        task.check_stopped(cancel)?;
        verified.accepts_ranges = true;
        *task.browser_verification.lock().unwrap() = Some(verified.clone());
        // Release the full-body stream and its admission slots before any
        // range workers start. Failed probes leave the original GET untouched.
        task.prefetched.lock().unwrap().take();
    }
    Ok(verified)
}

async fn probe(
    client: &Client,
    request: reqwest::RequestBuilder,
    task: &DownloadTask,
    cancel: &CancellationToken,
    verified: &ProbeResult,
    total: u64,
) -> bool {
    use crate::health::Cause;
    let Ok((mut response, _origin, _global)) = send_admitted(
        client,
        request,
        cancel,
        Some(&task.health),
        #[cfg(feature = "test-tools")]
        None,
    )
    .await
    else {
        return false;
    };
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let cause = if response.status() == StatusCode::TOO_MANY_REQUESTS {
                Cause::Http429
            } else {
                Cause::Http503
            };
            task.health.cause(cause);
            let delay =
                retry_after(response.headers(), Utc::now()).unwrap_or(Duration::from_secs(2));
            origin_budget(response.url()).cool_down(delay).await;
            return false;
        }
        StatusCode::OK => {
            task.health.cause(Cause::RangeIgnored);
            return false;
        }
        status => {
            if status.is_client_error() {
                task.health.cause(Cause::Http4xx);
            } else if status.is_server_error() {
                task.health.cause(Cause::Http5xx);
            }
            return false;
        }
    }
    if verified.final_url.as_ref() != Some(response.url())
        || representation_validator(response.headers()) != verified.validator
    {
        task.health.cause(Cause::SourceChanged);
        return false;
    }
    if reject_html_page(response.headers()).is_err()
        || parse_content_range(response.headers()) != Some((0, 0, Some(total)))
    {
        task.health.cause(Cause::RangeInvalid);
        return false;
    }
    // Read exactly one byte, not an unbounded body from an untrusted server.
    matches!(response.chunk().await, Ok(Some(chunk)) if chunk.len() == 1)
        && matches!(response.chunk().await, Ok(None))
}
