# Fetchrail architecture

[← Back to the README](../README.md)

Fetchrail combines a Rust transfer engine, a Tauri desktop shell, a React interface, and a browser companion. The desktop app and native-messaging host share one executable.

## Repository map

| Path | Responsibility |
| --- | --- |
| `src/` | React interface, download list, queues, settings, and download confirmation. |
| `src-tauri/src/engine.rs` | Download scheduling, HTTP transfers, range validation, partial files, and finalization. |
| `src-tauri/src/diagnostics.rs`, `src/Diagnostics.tsx` | Bounded measured diagnostics, real progress events, local reports and separate per-run sharing; see [methods](diagnostics.md). |
| `src-tauri/src/analytics.rs`, `src/Privacy.tsx`, `update-service/analytics.mjs` | Optional native consent, memory-only counters and protected daily aggregates; see [analytics](analytics.md). |
| `src-tauri/src/model.rs` | Download, queue, category, and settings models. |
| `src-tauri/src/rate_limit.rs` | Shared token buckets for global and per-download bandwidth limits. |
| `src-tauri/src/torrent.rs` and `src-tauri/native/torrent.cpp` | Bounded worker bridge and native libtorrent session, alerts, storage, peers and fast resume. |
| `src-tauri/src/lib.rs` | Tauri commands, events, tray behavior, and application startup. |
| `src-tauri/src/install.rs` | Windows setup, removal, shortcuts, and signed updates. |
| `src-tauri/src/browser_extension.rs` | Embedded companion builds and their stable folders. |
| `src-tauri/src/native_host.rs` and `native_protocol.rs` | Native-messaging mode and request validation. |
| `src-tauri/src/browser_bridge.rs` | Authenticated loopback connection to the running application. |
| `browser-extension/` | Chromium and Firefox manifests, background routing, and companion interface. |
| `scripts/` | Build helpers, host registration, transfer checks, and release packaging. |

## Transfer engine

An HTTP transfer starts with one GET, and the bytes start flowing immediately ("start, then grow"). A fresh download asks for `bytes=0-`. That response supplies the length, validator and filename, then keeps streaming as the first connection. If it has not answered within 250 ms, a HEAD asks for the same description. When the HEAD answers first, without a redirect, with a length, `Accept-Ranges: bytes`, a validator and a file name (from `Content-Disposition`, or a URL that ends in one), range requests start at once. The first connection takes the GET's answer if it comes from the same URL with the same length and validator, and otherwise requests its own range. The HEAD goes out after the GET, so a single-use link is spent by the GET. A download with mirrors asks for `bytes=0-0` first instead, so that checking each mirror can take its own permit for the site. For files with a known length and a representation validator, Fetchrail divides the representation into non-overlapping ranges and fetches them concurrently through a shared HTTP client. Connection counts adapt to file size and server support within the configured limit.

- A `206` for the whole file proves range support. Range workers fetch the other ranges, and the first connection stops at the end of its range unless the next one is still unclaimed.
- A browser capture's verified `200` response is the first connection, but range support is not yet proven. The first valid range response proves it.
- A refusal before proof makes the range workers stand down without writing, and the first connection finishes the file alone. A refusal is a `200`, a `4xx`, an invalid `Content-Range`, a changed validator, or no answer within three seconds of the first connection reaching its boundary. Single-use links are never requested twice for the same bytes.

The HTTP client enables adaptive HTTP/2 receive windows. Each transfer buffers small network chunks into 1 MiB disk writes, and flushes buffered bytes on completion, pause, and failure. Transient request and body errors retry only the affected segment from its saved offset while healthy connections continue. A connection whose body stays silent for 15 seconds is replaced, well before the 30-second read timeout. Each range gets five attempts (more to reach every qualified mirror, at most eight), with exponential backoff capped at 10 seconds plus jitter. A range that uses up its attempts while other ranges complete, or keep receiving data and fail less often, goes back on the queue for another worker, up to twice. A single stream continues an interrupted body with a validated range request when the file has a representation validator, and restarts from zero on the server's response if it ignores the range. Without a validator it restarts from zero. Permanent errors still stop the whole transfer.

Validated large multipart transfers write non-overlapping ranges into one private sparse staging file with synced per-range SHA-256 checkpoints. Parts stage in a hidden, private `.fetchrail-<id>` folder beside the destination, chosen when the transfer first starts and saved in the catalog. The chosen drive holds every byte and its free space is the one checked. On the same filesystem, Fetchrail hard-links a complete staging file into a destination-local temporary name. Parts saved elsewhere, by an older build in the app data folder or before a paused download moved to another folder, follow the file when the transfer starts, and a new download's staging folder follows its file when a server-supplied name sorts it into another folder: a rename on the same volume, otherwise a synced copy that leaves unwritten ranges as holes and replaces the target folder in one rename. On a file system without hard links (FAT, exFAT) the finished staging file is renamed into place instead, never replacing an existing file; a note in the staging folder lets a resume put it back if publication is interrupted. Legacy multipart transfers use a checked streaming copy. Windows attachment policy runs before publication, and every byte is verified against a pre-scan digest or durable range commitments. Qualifying Windows checks can overlap scanning under a change notification; any change or unavailable proof retains protected verification. A versioned recovery journal commits the verified content and file identity. Interrupted publications reverify those commitments before no-overwrite publication. Final renames and state writes are serialized to prevent collisions between simultaneous downloads. See [Windows finalization](windows-finalization.md).

If a server ignores ranges after they were proven, Fetchrail discards the segmented attempt and retries as a single stream. Progress events are emitted at a bounded rate so a fast connection does not trigger a React render for every network chunk. Failed transfers stop their progress reporter.

Global and per-file token buckets shape streamed writes in bounded slices and react to live limit changes. Each file's connections share its bucket, and all files share the global bucket. Network buffering can cause brief initial bursts; limits govern sustained transfer throughput. Throttle waits are cancellable.

The dispatcher starts a download as soon as it is added or resumed, or another download frees its slot. It also checks scheduled file starts, retries and queue start/stop windows every 400 ms. A closed or paused queue cancels active network work back to Queued while preserving parts. The scheduler and desktop batch insertion share a lock; desktop batches persist once and return per-item validation errors. HTML landing pages without an attachment disposition are rejected with instructions to use the browser companion.

## Torrent engine

The native torrent session is created lazily on a dedicated control thread. A bounded request channel carries owned JSON across the Rust/C++ boundary; C++ catches exceptions and Rust frees every native response. libtorrent owns network, disk and hashing workers. Windows uses static dependencies, OS caching and the mmap disk backend, with cache-flush acknowledgement before reporting completed payload.

The scheduler admits HTTP and torrent downloads to the same queues and concurrency budget; completed torrents use a separate seed budget. A two-second bandwidth broker allocates the global download cap between the HTTP token bucket and native session, reclaiming unused capacity while retaining a probe allocation. The native peer-class filter includes LAN and loopback peers in that cap.

Imports resolve and validate metadata before committing payload. v1/v2 hashes reject hybrid duplicates. File path claims cover every payload file, including skipped files, and serialize with HTTP admission and filename changes. Moves retain both old and new claims until acknowledgement. Removal waits for native storage closure before deleting only validated payload paths.

Alerts produce batched summaries every scheduler tick; the visible inspector requests its selected tab once per second. Transfer, file and peer lists render only visible rows. Native resume data checkpoints periodically and during shutdown; private catalog records preserve selections and sharing controls without broadcasting large priority arrays.

## Resume and persistent state

Download history, queues, settings, and partial segments live in the Tauri per-user application-data directory. Scheduled starts are stored in UTC and survive process restarts and wake.

Transfers interrupted by process exit recover as paused. Pausing closes network streams and frees a download slot.

Resume reprobes the URL. Saved partial files are reused only when their recorded range layout, total length, and representation validator still match. Changed or unverifiable representations restart safely.

The representation validator follows RFC 9110 §8.8.2.2 and Chrome's strong-validator rule:

- A strong (non-`W/`) ETag is preferred. It is sent as `If-Range` and must match on every range response.
- Otherwise, a `Last-Modified` date qualifies when the response `Date` is at least 60 seconds later. A file that changed within the last minute does not qualify. A date is never sent as `If-Range`, because some servers answer a date-based `If-Range` with the whole file. Instead, every `206` response must repeat the same `Last-Modified` value and an exact `Content-Range` start, end and total.
- Without either, the file downloads on one connection, and an interruption restarts it from the beginning.

A single-instance guard prevents two engines from racing over the same state or partial files.

Fetchrail retains the `com.rrmtools.braid` application identifier, native-host name, and Firefox extension ID for compatibility with existing installations. The rename changes the visible brand, package names, and new executable; it keeps existing history and partial files in place. The Windows uninstall registry key also remains stable. New setup installs `Fetchrail.exe`; an existing copy updated in place can keep its legacy `Braid.exe` path until setup is run again.

## File categories

When no folder is explicitly chosen, a file goes to the matching category's folder or the default download directory. A category destination can be an absolute path or a folder name relative to the default directory.

If a server supplies a filename later, a download that has not started follows its matching category. Categories, extensions, and folders are editable in the desktop settings.

## Browser bridge

Browsers launch `fetchrail.exe` using standard native messaging. Browser launch arguments select a lightweight native-host mode that validates a small versioned JSON request and forwards it to the running app. If the app is closed, the host starts `fetchrail.exe --background` and retries.

The app creates a random loopback port and a high-entropy session token under the current user's application-data directory. The bridge binds to `127.0.0.1`; every host-to-app request must carry the token. The public native protocol rejects non-HTTP(S) schemes, oversized requests, and malformed IDs.

Automatic browser routing pauses eligible downloads, asks the engine to verify size and content type, and cancels the browser transfer only after acceptance. The verified response stays open for the transfer, so a single-use link is never requested twice. While a capture waits for its confirmation prompt, that open response holds an origin permit and a global permit. Waiting prompts hold at most a quarter of either limit, rounded up (16 of the 64 global requests), and never an origin's last permit, so a prompt never stalls that site's other downloads; at one request per site, captures that need a prompt stay in the browser. A waiting prompt never gives its response up. Instead each caught download reserves its prompt's place: the extension asks before it pauses the browser download, and the app reserves again before its verification GET. A capture that would exceed these limits is refused there, so the file continues in the browser untouched (reason `PROMPTS_FULL`). A place counts for the site it was reserved for; when the verification GET is redirected to another site, which then holds the permit, the capture must also fit that site's limits, or it is refused after the GET and the browser resumes the file. The extension's reservation expires after 15 s; a closed app has no waiting prompts, so the question never starts it. Page-batch items waiting to start release their oldest responses instead and request the file again when they start; that answer must match the verified identity. These checks establish compatibility rather than cryptographic content identity. With opt-in host access and session support, a whitelist of final-GET headers is forwarded; reqwest strips Cookie and Authorization on cross-host/port redirects. Private `StoredDownload` records persist context for unfinished transfers without exposing it in public `DownloadRecord` events or responses.

Browser batches persist their tab, index and transfer options in extension local storage. Request observations use bounded, expiring session storage to survive background-worker suspension. So do pickup decisions and waits for a download's first bytes (download IDs only). Pickup counts record how many downloads were tried and accepted, and a reason code for each one left in the browser, with no URLs or filenames. Only batch tabs and their popups can drive the injected button follower; page senders can request a bounded step but cannot read or control engine data. Ambiguous and unsupported pages retain manual controls and browser fallback.

See the [companion guide](../browser-extension/README.md) for routing behavior and limitations.
