import assert from "node:assert/strict";
import { verifyChildWaves } from "./fixtures/tail-waves.mjs";

const child = (start, end, at = 1, finishedAt = 2) => ({ start, end, at, finishedAt });
const first = [child(10, 31), child(32, 52), child(53, 73)];
const second = [child(74, 81, 3, 4), child(82, 89, 3, 4)];
assert.equal(verifyChildWaves([first[2], ...second, first[0], first[1]], 89, 64, true), 2);
assert.equal(verifyChildWaves(first.map(c => ({ ...c, finishedAt: null })), 89, 64, false), 1);
assert.throws(() => verifyChildWaves([first[0], child(31, 52), first[2], ...second], 89, 64, true));
assert.throws(() => verifyChildWaves([first[0], child(33, 52), first[2], ...second], 89, 64, true));
assert.throws(() => verifyChildWaves([first[0], first[1], child(53, 74), ...second], 89, 64, true));
assert.throws(() => verifyChildWaves([first[0], first[1]], 89, 64, false));
assert.throws(() => verifyChildWaves([...first, child(74, 89, 1, 4)], 89, 64, true));
assert.throws(() => verifyChildWaves(first, 89, 64, true));
console.log("PASS: wave coverage, cancellation extent, missing/duplicated bytes, cross-wave ranges and early next-wave requests");
