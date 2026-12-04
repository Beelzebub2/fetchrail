// Compare the native browser handoff with manual addition in an isolated desktop instance.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { createServer } from "node:http";
import { connect } from "node:net";
import { mkdir, readFile, rmdir, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import { createFixture } from "./test-runtime.mjs";
import { parseStateSnapshot } from "./state-snapshot.mjs";

assert(process.argv[2], "Pass the desktop executable path [--expect-parallel]");
const exe = resolve(process.argv[2]);
const scratch = fileURLToPath(new URL("../artifacts/benchmarks/", import.meta.url));
await mkdir(scratch, { recursive: true });
const fixture = await createFixture("capture-benchmark", scratch);
const local = join(fixture.root, "local");
const roaming = join(fixture.root, "roaming");
const temp = join(fixture.root, "temp");
await Promise.all([local, roaming, temp].map(path => mkdir(path)));
Object.assign(fixture.env, {
  LOCALAPPDATA: local,
  APPDATA: roaming,
  TEMP: temp,
  TMP: temp,
  WEBVIEW2_USER_DATA_FOLDER: join(local, "webview"),
});
const data = Buffer.alloc(32 * 1024 ** 2);
for (let i = 0; i < data.length; i++) data[i] = (i * 13 + (i >>> 16)) & 255;
const hash = bytes => createHash("sha256").update(bytes).digest("hex");
const expected = hash(data);
let stats;
const server = createServer((req, res) => {
  const range = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range ?? "");
  const start = range ? Number(range[1]) : 0;
  const end = range?.[2] ? Number(range[2]) : data.length - 1;
  const headers = { "Content-Type": "application/octet-stream", "Content-Length": end-start+1,
    "Content-Disposition": 'attachment; filename="fixture.bin"', ETag: '"v1"', "Accept-Ranges": "bytes" };
  if (range) headers["Content-Range"] = `bytes ${start}-${end}/${data.length}`;
  res.writeHead(range ? 206 : 200, headers);
  if (req.method === "HEAD") return res.end();
  if (end === start) { stats.probes++; return res.end(data.subarray(start, end+1)); }
  const run = stats;
  if (range) run.ranges++;
  run.peak = Math.max(run.peak, ++run.active);
  let offset = start;
  // Independent per-response pacing makes lost parallelism visible.
  const timer = setInterval(() => {
    if (res.writableNeedDrain) return;
    const next = Math.min(end+1, offset+64*1024);
    res.write(data.subarray(offset, next));
    offset = next;
    if (offset > end) { clearInterval(timer); res.end(); }
  }, 8);
  res.once("close", () => { clearInterval(timer); run.active--; });
});
let bridge;
function call(method, params = {}, id = randomUUID()) {
  return new Promise((done, reject) => {
    const socket = connect(bridge.port, "127.0.0.1");
    let reply = "";
    socket.setEncoding("utf8").setTimeout(12000);
    socket.on("timeout", () => socket.destroy(new Error("Fixture bridge timed out")));
    socket.on("error", reject);
    socket.on("connect", () => socket.write(JSON.stringify({token: bridge.token, request:{v:1,id,method,params}})+"\n"));
    socket.on("data", chunk => {
      reply += chunk;
      if (!reply.includes("\n")) return;
      socket.end();
      try {
        const message = JSON.parse(reply);
        assert(message.ok, message.error?.message);
        done(message.result);
      } catch (e) { reject(e); }
    });
    socket.on("end", () => { if (!reply.includes("\n")) reject(new Error("Incomplete fixture bridge response")); });
  });
}
let app;
const results = [];
try {
  await writeFile(join(fixture.stateDir,"settings.json"), JSON.stringify({defaultDownloadDir:join(fixture.root,"out"),
    autoUpdate:false,launchOnStart:false,maxConcurrentDownloads:3,connectionsPerDownload:8,minSegmentSizeMb:4,performanceAuto:false}));
  await new Promise(done => server.listen(0,"127.0.0.1",done));
  app = spawn(exe,["--background"],{env:fixture.env,
    stdio:["ignore","ignore","inherit"],windowsHide:true});
  await new Promise((done,reject) => { app.once("spawn",done); app.once("error",reject); });
  for (let i=0;i<200;i++) {
    assert.equal(app.exitCode,null,"Isolated desktop exited before opening its bridge");
    try { bridge=JSON.parse(await readFile(join(fixture.stateDir,"browser-bridge.json"))); await call("ping"); break; }
    catch(e) { if (i===199) throw e; await delay(100); }
  }
  for (const route of ["browser","manual","manual","browser"]) {
    stats = {active:0,peak:0,probes:0,ranges:0};
    const browser = route==="browser";
    const params = {source:browser?"browserBatch":"popup",items:[{url:`http://127.0.0.1:${server.address().port}/fixture.bin`}]};
    if (browser) params.handoffProtocol=2;
    const receipt=randomUUID(), start=performance.now();
    const added=await call("addDownloads",params,receipt);
    assert.equal(added.accepted,1);
    if (browser) await call("commitHandoff",{handoffId:receipt,autoStart:true,source:"browserBatch"});
    let row;
    while (performance.now()-start<60000) {
      row=(await call("getDownloads")).downloads.find(r=>r.id===added.ids[0]);
      if (row?.status==="completed") break;
      assert.notEqual(row?.status,"failed");
      await delay(50);
    }
    const seconds=(performance.now()-start)/1000;
    assert.equal(row?.status,"completed");
    const records=parseStateSnapshot(await readFile(join(fixture.stateDir,"downloads.json")));
    const output=records.find(r=>r.id===row.id);
    assert.equal(hash(await readFile(output.destination)),expected);
    const result={route,seconds:+seconds.toFixed(3),MiBps:+(32/seconds).toFixed(2),peak:stats.peak,
      oneByteProbes:stats.probes,rangeBodies:stats.ranges,planned:output.plannedRanges,sha256:expected};
    results.push(result);
    console.log(JSON.stringify(result));
  }
  assert(results.filter(r=>r.route==="manual").every(r=>r.peak>1 && r.rangeBodies>1));
  if (process.argv.includes("--expect-parallel"))
    assert(results.filter(r=>r.route==="browser").every(r=>r.peak>1 && r.rangeBodies>1),"Eligible browser captures stayed single-stream");
} finally {
  if (app?.pid && app.exitCode===null && app.signalCode===null) {
    const stopped=new Promise(done=>app.once("exit",done));
    app.kill();
    await stopped;
  }
  server.closeAllConnections();
  await new Promise(done=>server.close(done));
  await fixture.cleanup();
  if (process.platform === "win32" && process.env.LOCALAPPDATA) {
    // Tauri can create an empty identity folder through the Windows known-folder API.
    const identity = fixture.env.FETCHRAIL_TEST_ID.replaceAll("-", "");
    await rmdir(join(process.env.LOCALAPPDATA, "com.rrmtools.braid.fixture" + identity))
      .catch(error => { if (error.code !== "ENOENT") throw error; });
  }
}
