import assert from "node:assert/strict";
import { join } from "node:path";
import { createFixture } from "./test-runtime.mjs";
import { awaitCheckpointRetry, openTorrentHarness } from "./torrent-fixture.mjs";

const fixture = await createFixture("missing-harness");
try {
  const harness = openTorrentHarness(join(fixture.root, "missing-harness"), fixture.root, "state");
  await assert.rejects(harness.call({op:"create"}), /ENOENT/);
  await Promise.race([
    harness.close(),
    new Promise((_, reject) => { const timer = setTimeout(() => reject(Error("Missing harness must close promptly")), 2000); timer.unref(); }),
  ]);
  await assert.rejects(harness.call({op:"create"}), /closed/);
  console.log("PASS: missing torrent fixture executables fail and close promptly.");
} finally { await fixture.cleanup(); }

const fresh = { checkpointAgeMs: 200, checkpointPending: false, checkpointSubmissionErrors: 1 };
const stale = { ...fresh, checkpointAgeMs: 30200 };
function retryScenario(observations, { elapsed = 25 } = {}) {
  let time = 100 + elapsed, reads = 0, current;
  const lastMarkerPresentAt = 100;
  const pending = awaitCheckpointRetry({
    lastMarkerPresentAt,
    now: () => time,
    sleep: async ms => { time += ms; },
    health: async () => {
      current = observations[Math.min(reads++, observations.length - 1)];
      time += current.readMs ?? 0;
      return { torrentHealth: current.native };
    },
    resumeExists: async () => {
      time += current.fileMs ?? 0;
      return current.resumePresent;
    },
  });
  return { pending, reads: () => reads };
}

// The native file can already exist while cached health is still 30 seconds old;
// only the later freshly published snapshot may complete the assertion.
const race = retryScenario([
  { native: stale, resumePresent: true },
  { native: fresh, resumePresent: true },
]);
const result = await race.pending;
assert.equal(race.reads(), 2);
assert.equal(result.report.torrentHealth, fresh);
assert.equal(result.observedAt, 175);

const invalid = [
  ["stale", { native: stale, resumePresent: true }],
  ["missing-file", { native: fresh, resumePresent: false }],
  ["pending", { native: { ...fresh, checkpointPending: true }, resumePresent: true }],
  ["missing-pending-state", { native: { ...fresh, checkpointPending: undefined }, resumePresent: true }],
  ["missing-rejection", { native: { ...fresh, checkpointSubmissionErrors: 0 }, resumePresent: true }],
  ["missing-counter", { native: { ...fresh, checkpointSubmissionErrors: undefined }, resumePresent: true }],
  ["duplicate-rejection", { native: { ...fresh, checkpointSubmissionErrors: 2 }, resumePresent: true }],
  ["missing-health", { native: null, resumePresent: true }],
  ["missing-age", { native: { ...fresh, checkpointAgeMs: null }, resumePresent: true }],
  ["invalid-age", { native: { ...fresh, checkpointAgeMs: -1 }, resumePresent: true }],
  ["age-at-bound", { native: { ...fresh, checkpointAgeMs: 5000 }, resumePresent: true }],
];
for (const [label, observation] of invalid) {
  await assert.rejects(retryScenario([observation]).pending, /Timed out: automatic checkpoint retry/, label);
}
for (const [label, fileMs] of [["at-deadline", 25], ["late", 26]]) {
  // Health can turn fresh, and the file can be present, but not within the budget.
  const scenario = retryScenario([
    { native: stale, resumePresent: true },
    { native: fresh, resumePresent: true, fileMs },
  ], { elapsed: 4925 });
  await assert.rejects(scenario.pending, /Timed out: automatic checkpoint retry/, label);
  assert.equal(scenario.reads(), 2);
}
const justInTime = retryScenario([
  { native: stale, resumePresent: true },
  { native: fresh, resumePresent: true, fileMs: 24 },
], { elapsed: 4925 });
assert.equal((await justInTime.pending).observedAt, 5099);
assert.equal(justInTime.reads(), 2);
const expired = retryScenario([{ native: fresh, resumePresent: true }], { elapsed: 5000 });
await assert.rejects(expired.pending, /Timed out: automatic checkpoint retry/);
assert.equal(expired.reads(), 0);
console.log("PASS: checkpoint retry requires fresh durable observation before the original 5 s deadline.");
