import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

export const localTorrentConfig = { dht: false, lsd: false, upnp: false, connections: 50, protocol: 1, listenInterfaces: "127.0.0.1:0" };
export async function until(check, label, timeout = 30000, cadence = 100) {
  const end = Date.now() + timeout;
  while (Date.now() < end) { const result = await check(); if (result) return result; await delay(cadence); }
  throw Error(`Timed out: ${label}`);
}
// Native resume publication and the manager's cached health snapshot are separate
// observations. A visible file can briefly coexist with the preceding checkpoint's
// health. Require BOTH fresh health and durable file within the original retry bound.
export async function awaitCheckpointRetry({ health, resumeExists, lastMarkerPresentAt,
  now = () => performance.now(), sleep = delay }) {
  const deadline = lastMarkerPresentAt + 5000;
  let last = {};
  while (now() < deadline) {
    const report = await health(), native = report?.torrentHealth;
    const resumePresent = await resumeExists();
    const observedAt = now();
    const age = native?.checkpointAgeMs;
    const fresh = Number.isSafeInteger(age) && age >= 0 && age < 5000;
    last = { resumePresent, pending: native?.checkpointPending,
      submissionErrors: native?.checkpointSubmissionErrors, age, elapsedMs: observedAt - lastMarkerPresentAt };
    if (observedAt < deadline && resumePresent && native?.checkpointPending === false
      && native.checkpointSubmissionErrors === 1 && fresh) return { report, observedAt };
    if (observedAt >= deadline) break;
    await sleep(Math.min(50, deadline - observedAt));
  }
  throw Error("Timed out: automatic checkpoint retry after submission rejection: " + JSON.stringify(last));
}
export function openTorrentHarness(executable, root, name) {
  const child = spawn(executable, [join(root, name)], { windowsHide: true, stdio: ["pipe", "pipe", "pipe"] });
  const waiting = [];
  let ended = false;
  const closed = new Promise(done => child.once("close", code => {
    ended = true;
    for (const pending of waiting.splice(0)) pending.reject(Error(`Harness exited: ${code}`));
    done(code);
  }));
  createInterface({ input: child.stdout }).on("line", line => {
    const pending = waiting.shift(); if (!pending) return;
    try { const value = JSON.parse(line); value.error ? pending.reject(Error(value.error)) : pending.resolve(value.ok); }
    catch (error) { pending.reject(error); }
  });
  child.stderr.on("data", bytes => process.stderr.write(bytes));
  child.on("error", error => { ended = true; for (const pending of waiting.splice(0)) pending.reject(error); });
  return { child, closed, call(request) {
    if (ended) return Promise.reject(Error("Harness is closed"));
    return new Promise((resolve, reject) => {
      waiting.push({ resolve, reject: error => reject(Error(`${name}: ${request.op}: ${error.message}`)) });
      child.stdin.write(JSON.stringify(request) + "\n");
    });
  }, async close() { child.stdin.end(); await closed; } };
}
