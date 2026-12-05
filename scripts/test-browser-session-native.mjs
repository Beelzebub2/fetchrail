import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { join } from "node:path";

// Run the real session queue and native protocol tests without building libtorrent.
const root = fileURLToPath(new URL("../", import.meta.url));
const out = join(root, "artifacts", "browser-session-native");
await mkdir(join(out, "src"), { recursive: true });
const model = await readFile(join(root, "src-tauri/src/model.rs"), "utf8");
const start = model.lastIndexOf("#[derive", model.indexOf("pub struct AddDownloadRequest"));
const end = model.lastIndexOf("#[derive", model.indexOf("pub struct QueueRecord"));
assert.ok(start >= 0 && end > start);
const path = (name) => JSON.stringify(join(root, "src-tauri/src", name).replaceAll("\\", "/"));
await writeFile(join(out, "src/lib.rs"), `#![allow(dead_code)]
mod platform { pub fn write_private_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> { std::fs::write(path,bytes) } }
mod state_store {
  const MAGIC: &[u8] = b"SEALED:";
  fn seal(bytes: &[u8]) -> Vec<u8> { [MAGIC, &bytes.iter().map(|b| b ^ 0xa5).collect::<Vec<_>>()].concat() }
  fn open(bytes: &[u8]) -> Vec<u8> { bytes.strip_prefix(MAGIC).map_or_else(|| bytes.to_vec(), |b| b.iter().map(|x| x ^ 0xa5).collect()) }
  pub fn read<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<T, String> { serde_json::from_slice(&open(&std::fs::read(path).map_err(|e| e.to_string())?)).map_err(|e| e.to_string()) }
  pub fn write<T: serde::Serialize + serde::de::DeserializeOwned>(path: &std::path::Path, value: &T) -> Result<(), String> {
    if let Ok(prev) = std::fs::read(path) { if serde_json::from_slice::<T>(&open(&prev)).is_ok() { std::fs::write(path.with_extension("json.backup"), prev).map_err(|e| e.to_string())?; } }
    std::fs::write(path, seal(&serde_json::to_vec(value).map_err(|e| e.to_string())?)).map_err(|e| e.to_string())
  }
}
mod model { use chrono::{DateTime,Utc}; use serde::{Serialize,Deserialize}; ${model.slice(start, end)} }
#[path = ${path("browser_session.rs")}] mod browser_session;
#[path = ${path("native_protocol.rs")}] mod native_protocol;
#[path = ${path("browser_handoff.rs")}] mod browser_handoff;
`);
await writeFile(join(out, "Cargo.toml"), `[package]
name = "fetchrail-browser-session-check"
version = "0.0.0"
edition = "2021"
[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", features = ["serde"] }
uuid = { version = "1", features = ["serde", "v4"] }
url = "2"
tokio = { version = "1", features = ["sync", "macros", "rt"] }
`);
const child = spawn("cargo", ["test", "--manifest-path", join(out, "Cargo.toml"), "--offline"], { cwd: root, stdio: "inherit", windowsHide: true });
child.on("error", (error) => { console.error(error.message); process.exitCode = 1; });
child.on("exit", (code) => { process.exitCode = code ?? 1; });
