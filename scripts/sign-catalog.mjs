// Signs src-tauri/catalog/v2/catalog.json for installed copies of Devluma, which download it
// (and catalog.json.sig) from the public repository. Run it after every catalog change and
// commit both files; a Rust test fails while the signature doesn't match.
//
// Devluma 1.x reads src-tauri/catalog/catalog.json: sign that one with --v1. It may only hold
// package types 1.0 knows.
//
// Usage: node scripts/sign-catalog.mjs [--v1] [private key path]
// A key password comes from TAURI_SIGNING_PRIVATE_KEY_PASSWORD (none by default).

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const args = process.argv.slice(2).filter((a) => a !== "--v1");
const v1 = process.argv.includes("--v1");
const path = v1 ? "src-tauri/catalog/catalog.json" : "src-tauri/catalog/v2/catalog.json";
const catalog = join(root, path);
const key = args[0] ?? join(homedir(), ".tauri", "devluma-catalog.key");

if (readFileSync(catalog).includes("\r")) {
  throw new Error(
    "catalog.json has CRLF line endings; the published file has LF, so the signature wouldn't match.",
  );
}
execFileSync("cargo", ["tauri", "signer", "sign", "-f", key, catalog], {
  cwd: root,
  env: {
    ...process.env,
    TAURI_SIGNING_PRIVATE_KEY_PASSWORD: process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? "",
  },
  stdio: ["ignore", "ignore", "inherit"],
});
console.log(`Signed ${path}`);
