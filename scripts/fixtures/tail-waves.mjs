import assert from "node:assert/strict";

// Derive wave coverage from served child intervals, independently of the
// periodically sampled application health counters.
export function verifyChildWaves(children, parentEnd, limit, completed) {
  const ordered = [...children].sort((a, b) => a.start - b.start);
  assert(ordered.length > 0);
  let cursor = ordered[0].start, wave = 0;
  let waveEnd = Math.min(cursor + limit - 1, parentEnd);
  let priorFinish = 0, currentFinish = 0;
  for (const child of ordered) {
    if (cursor > waveEnd) {
      wave++;
      priorFinish = currentFinish;
      currentFinish = 0;
      waveEnd = Math.min(cursor + limit - 1, parentEnd);
    }
    assert.equal(child.start, cursor, "Child ranges must cover each wave without gaps or overlap");
    assert(child.end >= cursor && child.end <= waveEnd, "A child cannot cross the wave boundary");
    if (completed) {
      assert(Number.isFinite(child.finishedAt) && child.finishedAt >= child.at);
      assert(child.at >= priorFinish, "The next wave must wait for every prior response to finish");
      currentFinish = Math.max(currentFinish, child.finishedAt);
    }
    cursor = child.end + 1;
  }
  assert.equal(cursor, (completed ? parentEnd : waveEnd) + 1, "Expected complete wave coverage");
  return wave + 1;
}
