// Runs in the extension's isolated world only after the user enables site access.
// A page can revoke a blob URL before downloads.onCreated reaches the worker.
// Open a handle on the click. No bytes leave this tab without a matching download.
(() => {
  const handles = new Map();
  let enabled = false;
  const clear = key => {
    const entry = handles.get(key);
    if (!entry) return;
    clearTimeout(entry.timer);
    entry.controller.abort();
    handles.delete(key);
  };
  const refresh = async () => {
    const { automaticDownloads, useBrowserSession, captureRules } =
      await chrome.storage.local.get(["automaticDownloads", "useBrowserSession", "captureRules"]);
    const excluded = captureRules?.excludedHosts?.some(host => typeof host === "string" &&
      (location.hostname === host.toLowerCase() || location.hostname.endsWith("." + host.toLowerCase())));
    enabled = automaticDownloads !== false && useBrowserSession === true && !excluded;
    if (!enabled) for (const key of handles.keys()) clear(key);
  };
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && (changes.automaticDownloads || changes.useBrowserSession || changes.captureRules)) void refresh();
  });
  void refresh();
  globalThis.fetchrailTakeClickedBlob = url => {
    const entry = handles.get(url);
    if (!entry || !enabled) return null;
    clearTimeout(entry.timer);
    handles.delete(url);
    return entry.response;
  };
  window.addEventListener("click", event => {
    if (!enabled || !chrome.runtime?.id) return;
    const link = event.composedPath().find(node => node instanceof HTMLAnchorElement && node.hasAttribute("download"));
    const url = link?.href;
    if (!url?.startsWith("blob:") || new URL(url).origin !== location.origin) return;
    clear(url);
    if (handles.size >= 8) clear(handles.keys().next().value);
    const controller = new AbortController();
    const response = fetch(url, { signal: controller.signal }).catch(() => null);
    handles.set(url, { controller, response, timer: setTimeout(() => clear(url), 10000) });
    void chrome.runtime.sendMessage({ type: "clickedBlob", url }).catch(() => clear(url));
  }, true);
})();
