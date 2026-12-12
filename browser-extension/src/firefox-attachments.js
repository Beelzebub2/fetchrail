const firefoxAttachmentPermission = { permissions: ["webRequestBlocking"] };
const firefoxAttachmentFilter = { urls: ["http://*/*", "https://*/*"], types: ["main_frame", "sub_frame"] };
const firefoxResponseAttempts = new Map();
const FIREFOX_ATTACHMENT_LIMIT = 512 * 1024;
const FIREFOX_RESPONSE_WAIT = 3000;

function attachmentFilename(disposition) {
  if (!disposition) return "";
  const parts = [];
  let start = 0, quoted = false, escaped = false;
  for (let i = 0; i < disposition.length; i++) {
    const ch = disposition[i];
    if (escaped) { escaped = false; continue; }
    if (ch === "\\" && quoted) { escaped = true; continue; }
    if (ch === '"') { quoted = !quoted; continue; }
    if (ch === ";" && !quoted) { parts.push(disposition.slice(start, i)); start = i + 1; }
  }
  if (quoted || escaped) return "";
  parts.push(disposition.slice(start));
  if (parts[0].trim().toLowerCase() !== "attachment") return "";
  let plainName = "";
  for (let i = 1; i < parts.length; i++) {
    const eq = parts[i].indexOf("=");
    if (eq < 0) continue;
    const param = parts[i].slice(0, eq).trim().toLowerCase();
    const raw = parts[i].slice(eq + 1).trim();
    if (!raw) continue;
    if (param === "filename*") {
      const value = raw.startsWith('"') && raw.endsWith('"') && raw.length >= 2 ? raw.slice(1, -1) : raw;
      const match = /^utf-8'[^']*'(.*)$/i.exec(value);
      if (!match) continue;
      try {
        const decoded = decodeURIComponent(match[1]);
        if (!/[\x00-\x1f\x7f]/.test(decoded)) {
          const cleaned = cleanSuggestedName(decoded);
          if (cleaned) return cleaned;
        }
      } catch {}
    } else if (param === "filename") {
      let unquoted;
      if (raw.startsWith('"') && raw.endsWith('"') && raw.length >= 2) {
        unquoted = raw.slice(1, -1).replace(/\\(.)/g, "$1");
      } else {
        if (/[\s"]/.test(raw)) continue;
        unquoted = raw;
      }
      if (!/[\x00-\x1f\x7f]/.test(unquoted)) plainName = cleanSuggestedName(unquoted) || "";
    }
  }
  return plainName;
}

function smallFirefoxAttachment(details) {
  if (details.method !== "GET" || details.statusCode !== 200 || details.tabId < 0 || !/^https?:\/\//i.test(details.url)) return;
  const headers = Object.create(null);
  for (const { name, value } of details.responseHeaders ?? []) {
    const key = name.toLowerCase();
    if (Object.hasOwn(headers, key)) {
      if (["content-disposition", "content-length", "content-type", "etag", "content-encoding", "content-range"].includes(key)) return;
      continue;
    }
    headers[key] = value;
  }
  const disposition = headers["content-disposition"] ?? "";
  const filename = attachmentFilename(disposition);
  const length = headers["content-length"] ?? "";
  const size = /^[1-9]\d*$/.test(length) ? Number(length) : 0;
  const mime = headers["content-type"] ?? "";
  const etag = headers.etag ?? "";
  if (!filename || !size || size > FIREFOX_ATTACHMENT_LIMIT || !mime
    || headers["content-range"] != null || (headers["content-encoding"] ?? "identity").toLowerCase() !== "identity"
    || !/^"[\x21\x23-\x7e]*"$/.test(etag)) return;
  const item = { url: details.url, referrer: details.originUrl, filename, totalBytes: size, mime };
  if (isTorrentDownload(item)) return;
  return { item, etag };
}

function forgetFirefoxResponse(requestId, attempt) {
  if (firefoxResponseAttempts.get(requestId) !== attempt) return;
  firefoxResponseAttempts.delete(requestId);
  activeResponseHandoffs.delete(attempt.handoff.id);
  activeActions--;
}

async function releaseFirefoxResponse(requestId, attempt) {
  try {
    if (attempt.started) await abortHandoff(attempt.handoff);
    if (attempt.saved) await saveHandoff(attempt.handoff, true);
  } catch {
    // The durable intent can be reconciled after native messaging recovers.
    await recordOutcome(attempt.handoff, "recovery", "RECOVERY_FAILED");
  } finally { forgetFirefoxResponse(requestId, attempt); }
}

async function stageFirefoxResponse(details, { item, etag }, attempt) {
  const { handoff, generation, policyGeneration } = attempt;
  await observingRequests;
  const trace = recentRequests.get(requestKey(details));
  if (!trace?.headersObserved || trace.method !== "GET" || trace.url !== details.url) return {};
  const [{ captureRules, automaticDownloads }, batch] = await Promise.all([
    api.storage.local.get(["automaticDownloads", "captureRules"]), loadBatch(handoff.incognito),
  ]);
  if (automaticDownloads === false || captureExclusion(item, captureRules, trace.originalUrl)
    || (batch && !["stopped", "complete"].includes(batch.status))) return {};
  const origin = new URL(details.url).origin;
  const place = await reserveBrowserPrompt(handoff.id, origin);
  if (!place?.room || attempt.released) return {};
  await requireCapabilities(["addDownloads", "commitHandoff", "abortHandoff", "handoffReceipts"]);
  await ensureCaptureSession(generation);
  if (attempt.released || !useBrowserSession || policyGeneration !== capturePolicyGeneration) return {};
  await saveHandoff(handoff);
  attempt.saved = true;
  if (attempt.released) return {};
  handoff.stageStarted = true;
  await saveHandoff(handoff);
  if (attempt.released) return {};
  attempt.started = true;
  void notePickup(handoff, "ATTEMPTED");
  const staged = await nativeRequest("addDownloads", { source: "clickMonitor", handoffProtocol: 2, items: [{
    url: item.url, suggestedFileName: item.filename, expectedBytes: item.totalBytes, expectedMime: item.mime,
    expectedEtag: etag, requestContext: trace.context,
  }] }, handoff.id);
  if (staged.accepted !== 1 || !staged.ids[0] || attempt.released) return {};
  handoff.phase = "response-cancelling";
  await saveHandoff(handoff);
  await ensureCaptureSession(generation);
  if (attempt.released || !useBrowserSession || policyGeneration !== capturePolicyGeneration) return {};
  // No browser download ID exists. Only the matching channel's cancellation
  // can confirm ownership. Keep the receipt if the worker stops in this gap.
  attempt.cancelling = true;
  attempt.cancelTimer = setTimeout(() => forgetFirefoxResponse(details.requestId, attempt), FIREFOX_RESPONSE_WAIT);
  return { cancel: true };
}

function interceptFirefoxAttachment(details) {
  if (!useBrowserSession || captureInitializationError || firefoxResponseAttempts.size >= 8) return;
  const attachment = smallFirefoxAttachment(details);
  if (!attachment || firefoxResponseAttempts.has(details.requestId)) return;
  const handoff = {
    id: crypto.randomUUID(), incognito: !!details.incognito, requiresBrowserSession: true,
    responseHandoff: true, source: "clickMonitor", autoStart: false, phase: "response-staging", stageStarted: false,
  };
  const attempt = { handoff, generation: captureSessionGeneration, policyGeneration: capturePolicyGeneration, released: false };
  firefoxResponseAttempts.set(details.requestId, attempt);
  activeResponseHandoffs.add(handoff.id);
  activeActions++;
  let timer;
  const work = stageFirefoxResponse(details, attachment, attempt).catch(() => ({})).then(result => {
    if (!result.cancel) {
      // If the request was released, a staged copy must remain provisional
      // until the abort is acknowledged. Browser completion is unaffected.
      if (handoff.phase === "response-cancelling") handoff.phase = "response-staging";
      void releaseFirefoxResponse(details.requestId, attempt);
    }
    return result;
  });
  const deadline = new Promise(resolve => {
    timer = setTimeout(() => { attempt.released = true; resolve({}); }, FIREFOX_RESPONSE_WAIT);
  });
  return Promise.race([work, deadline]).finally(() => clearTimeout(timer));
}

function firefoxResponseEnded(details) {
  const attempt = firefoxResponseAttempts.get(details.requestId);
  if (!attempt || attempt.finishing) return;
  if (!attempt.cancelling) { attempt.released = true; return; }
  attempt.finishing = true;
  clearTimeout(attempt.cancelTimer);
  if (details.error !== "NS_ERROR_ABORT") {
    void releaseFirefoxResponse(details.requestId, attempt);
    return;
  }
  const { handoff } = attempt;
  handoff.phase = "response-cancelled";
  void saveHandoff(handoff).then(async () => {
    await commitResponseHandoff(handoff);
    consumeRequest(details);
    void notePickup(handoff, "ACCEPTED");
  }).catch(async () => {
    await recordOutcome(handoff, "recovery", "RECOVERY_FAILED");
  }).finally(() => forgetFirefoxResponse(details.requestId, attempt));
}

async function refreshFirefoxAttachmentPermission() {
  const event = api.webRequest.onHeadersReceived;
  const allowed = await api.permissions.contains(firefoxAttachmentPermission);
  if (allowed && !event.hasListener(interceptFirefoxAttachment)) {
    event.addListener(interceptFirefoxAttachment, firefoxAttachmentFilter, ["blocking", "responseHeaders"]);
  } else if (!allowed) {
    event.removeListener(interceptFirefoxAttachment);
    for (const attempt of firefoxResponseAttempts.values()) {
      if (!attempt.cancelling) attempt.released = true;
    }
  }
}

api.webRequest.onErrorOccurred.addListener(firefoxResponseEnded, firefoxAttachmentFilter);
api.webRequest.onCompleted.addListener(firefoxResponseEnded, firefoxAttachmentFilter);
api.permissions.onAdded.addListener(() => void refreshFirefoxAttachmentPermission().catch(() => {}));
api.permissions.onRemoved.addListener(() => void refreshFirefoxAttachmentPermission().catch(() => {}));
void refreshFirefoxAttachmentPermission().catch(() => {});
