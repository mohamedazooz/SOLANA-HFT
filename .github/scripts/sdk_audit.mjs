#!/usr/bin/env node
// SDK currency audit for the SOLANA-HFT workspace.
//
// Confirms that the *latest* upstream SDK revisions are the ones this
// repository actually builds against for the on-chain protocol adapters:
//
//   * Meteora DLMM  -> Rust `commons`        (git: MeteoraAg/dlmm-sdk)
//   * Kamino kLend  -> Rust `klend-interface` (git: Kamino-Finance/klend)
//   * Raydium CLMM / CPMM -> ported curve math in `arb-raydium`; the upstream
//     reference is the TypeScript `@raydium-io/raydium-sdk-v2` plus the
//     `raydium-io/raydium-clmm` / `raydium-cp-swap` program repos.
//
// It also reports drift for the supporting crates.io dependencies and the
// reference TypeScript SDKs. The audit is *report-first*: by default it never
// fails the build. Pass `--enforce` (or set SDK_AUDIT_ENFORCE=1) to fail when
// a pinned git SDK is not at the upstream default-branch HEAD.
//
// Requires only Node.js >= 18 (global fetch). No third-party dependencies.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

// --------------------------------------------------------------------------- //
// Configuration
// --------------------------------------------------------------------------- //

const CRATES = [
  "solana-pubkey",
  "solana-sdk",
  "solana-client",
  "solana-account-decoder-client-types",
  "solana-instruction",
  "solana-system-interface",
  "solana-message",
  "solana-transaction",
  "solana-keypair",
  "solana-secp256r1-program",
  "spl-token",
  "spl-token-2022",
  "anchor-lang",
  "fixed",
  "bytemuck",
];

// Renamed workspace deps: workspace key -> real crates.io package name.
const CRATE_ALIASES = {
  "solana-message-4": "solana-message",
  "solana-transaction-4": "solana-transaction",
  "solana-keypair-4": "solana-keypair",
  "solana-instruction-3": "solana-instruction",
};
const ALIAS_TO_KEY = Object.fromEntries(
  Object.entries(CRATE_ALIASES).map(([k, v]) => [v, k]),
);

// Reference TypeScript SDKs (not compiled here; tracked for parity work).
const NPM_PACKAGES = [
  "@meteora-ag/dlmm",
  "@meteora-ag/cp-amm-sdk",
  "@meteora-ag/dynamic-amm-sdk",
  "@raydium-io/raydium-sdk-v2",
  "@kamino-finance/klend-sdk",
  "@solana/kit",
  "@solana/web3.js",
  "jito-ts",
];

// Git-pinned Rust SDKs that must track upstream HEAD.
const GIT_PINS = [
  { label: "Meteora DLMM (commons)", dep: "commons", url: "https://github.com/MeteoraAg/dlmm-sdk" },
  { label: "Kamino kLend (klend-interface)", dep: "klend-interface", url: "https://github.com/Kamino-Finance/klend" },
];

const HTTP_TIMEOUT_MS = 20000;

// --------------------------------------------------------------------------- //
// Helpers
// --------------------------------------------------------------------------- //

async function httpJson(url, headers = {}) {
  const ctrl = new AbortController();
  const t = setTimeout(() => ctrl.abort(), HTTP_TIMEOUT_MS);
  try {
    const res = await fetch(url, { headers, signal: ctrl.signal });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return await res.json();
  } finally {
    clearTimeout(t);
  }
}

function gitHead(url) {
  const out = execFileSync("git", ["ls-remote", url, "HEAD"], {
    encoding: "utf8",
    timeout: HTTP_TIMEOUT_MS,
  });
  for (const line of out.split("\n")) {
    const parts = line.trim().split(/\s+/);
    if (parts.length === 2 && parts[1] === "HEAD") return parts[0];
  }
  throw new Error(`no HEAD ref for ${url}`);
}

function parseVersion(text) {
  const m = /^\s*[vV]?(\d+(?:\.\d+)*)/.exec(text || "");
  return m ? m[1].split(".").map(Number) : null;
}

// Classify a declared requirement against the latest published version.
// A major-only / partial requirement (e.g. "1" or "2.1") that is
// caret-compatible with `latest` is "ok" — the workspace already resolves to
// the newest compatible release. Only a *different major* (or a declared
// version newer than latest) is flagged.
function compare(declared, latest) {
  const d = parseVersion(declared);
  const l = parseVersion(latest);
  if (!d || !l) return "unknown";
  if (d.length === l.length && d.every((x, i) => x === l[i])) return "ok";
  const n = Math.min(d.length, l.length);
  let prefix = true;
  for (let i = 0; i < n; i++) if (d[i] !== l[i]) prefix = false;
  if (prefix && d.length <= l.length) return "ok";
  if (d[0] === l[0]) return "ok"; // same major -> caret-compatible
  // Different major: decide direction by numeric comparison.
  const dd = d.join(".");
  const ll = l.join(".");
  return cmpTuple(d, l) > 0 ? "drift" : "behind";
}

function cmpTuple(a, b) {
  const n = Math.max(a.length, b.length);
  for (let i = 0; i < n; i++) {
    const x = a[i] ?? 0;
    const y = b[i] ?? 0;
    if (x !== y) return x - y;
  }
  return 0;
}

function walkCargoTomls(dir, acc) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === ".git" || entry.name === "target") continue;
    const p = path.join(dir, entry.name);
    if (entry.isDirectory()) walkCargoTomls(p, acc);
    else if (entry.name === "Cargo.toml") acc.push(p);
  }
  return acc;
}

function depVersionFromLine(line) {
  line = line.trim();
  let m = /^([A-Za-z0-9_-]+)\s*=\s*"([^"]+)"/.exec(line);
  if (m) return [m[1], m[2]];
  m = /^([A-Za-z0-9_-]+)\s*=\s*\{(.*)\}/.exec(line);
  if (m) {
    const vm = /version\s*=\s*"([^"]+)"/.exec(m[2]);
    if (vm) return [m[1], vm[1]];
  }
  return null;
}

function collectVersions(root) {
  const versions = {};
  for (const file of walkCargoTomls(root, [])) {
    for (const line of fs.readFileSync(file, "utf8").split("\n")) {
      const parsed = depVersionFromLine(line);
      if (parsed && !(parsed[0] in versions)) versions[parsed[0]] = parsed[1];
    }
  }
  return versions;
}

function findGitPins(root) {
  const pins = {};
  const re = /([A-Za-z0-9_-]+)\s*=\s*\{[^}]*?git\s*=\s*"([^"]+)"[^}]*?rev\s*=\s*"([^"]+)"/gs;
  for (const file of walkCargoTomls(root, [])) {
    const text = fs.readFileSync(file, "utf8");
    let m;
    while ((m = re.exec(text))) {
      if (!(m[1] in pins)) pins[m[1]] = [m[2], m[3]];
    }
  }
  return pins;
}

// --------------------------------------------------------------------------- //
// Checks
// --------------------------------------------------------------------------- //

function checkGit(root) {
  const results = [];
  const pins = findGitPins(root);
  for (const spec of GIT_PINS) {
    const p = pins[spec.dep];
    if (!p) {
      results.push({ category: "git", name: spec.label, declared: "not found", latest: "?", status: "unknown", detail: "dependency not declared in any Cargo.toml", enforcing: true });
      continue;
    }
    const [, rev] = p;
    const declared = rev.slice(0, 12);
    let head;
    try {
      head = gitHead(spec.url);
    } catch (exc) {
      results.push({ category: "git", name: spec.label, declared, latest: "?", status: "unknown", detail: `ls-remote failed: ${exc.message}`, enforcing: true });
      continue;
    }
    const latest = head.slice(0, 12);
    const ok = head.startsWith(rev) || rev.startsWith(head);
    results.push({ category: "git", name: spec.label, declared, latest, status: ok ? "ok" : "behind", detail: ok ? "pin == upstream HEAD" : "pinned rev is not the upstream default-branch HEAD", enforcing: true });
  }
  return results;
}

async function checkCrates(root) {
  const results = [];
  const versions = collectVersions(root);
  for (const crate of CRATES) {
    const key = ALIAS_TO_KEY[crate] || crate;
    const declared = versions[crate] ?? versions[key] ?? "?";
    let latest;
    try {
      const data = await httpJson(`https://crates.io/api/v1/crates/${crate}`, { "User-Agent": "solana-hft-sdk-audit/1.0" });
      latest = data.crate.max_stable_version || data.crate.newest_version;
    } catch (exc) {
      results.push({ category: "crate", name: crate, declared, latest: "?", status: "unknown", detail: `crates.io error: ${exc.message}` });
      continue;
    }
    const status = declared === "?" ? "unknown" : compare(declared, latest);
    results.push({ category: "crate", name: crate, declared, latest, status });
  }
  return results;
}

async function checkNpm() {
  const results = [];
  for (const pkg of NPM_PACKAGES) {
    let latest;
    try {
      const data = await httpJson(`https://registry.npmjs.org/${pkg}/latest`);
      latest = data.version ?? "?";
    } catch (exc) {
      results.push({ category: "npm", name: pkg, declared: "reference", latest: "?", status: "unknown", detail: `npm error: ${exc.message}` });
      continue;
    }
    results.push({ category: "npm", name: pkg, declared: "reference", latest, status: "reference", detail: "reference SDK (not compiled in this workspace)" });
  }
  return results;
}

// --------------------------------------------------------------------------- //
// Reporting
// --------------------------------------------------------------------------- //

const STATUS_ICON = { ok: "✅", behind: "⚠️", drift: "🔵", reference: "📚", unknown: "❔" };

function render(checks) {
  const today = new Date().toISOString().slice(0, 10);
  const lines = ["# SDK currency audit", ""];
  lines.push(`_Generated ${today}. Report-first: only a stale git pin fails the build with \`--enforce\`._`);
  lines.push("");
  for (const [category, title] of [
    ["git", "On-chain adapter pins (must track upstream HEAD)"],
    ["crate", "Supporting crates.io dependencies"],
    ["npm", "Reference TypeScript SDKs (parity reference only)"],
  ]) {
    const rows = checks.filter((c) => c.category === category);
    if (!rows.length) continue;
    lines.push(`## ${title}`, "");
    lines.push("| SDK | Declared | Latest | Status | Notes |");
    lines.push("| --- | --- | --- | --- | --- |");
    for (const c of rows) {
      const icon = STATUS_ICON[c.status] || "❔";
      lines.push(`| ${c.name} | \`${c.declared}\` | \`${c.latest}\` | ${icon} ${c.status} | ${c.detail || ""} |`);
    }
    lines.push("");
  }
  const behind = checks.filter((c) => c.status === "behind");
  if (behind.length) {
    lines.push("## Action required", "");
    for (const c of behind) lines.push(`- **${c.name}**: pinned \`${c.declared}\` → latest \`${c.latest}\``);
    lines.push("");
  }
  return lines.join("\n");
}

function emitAnnotations(checks, enforce) {
  for (const c of checks) {
    if (c.status === "behind") {
      const level = c.enforcing && enforce ? "error" : "warning";
      console.log(`::${level} title=SDK behind upstream::${c.name}: ${c.declared} -> ${c.latest} (${c.detail || ""})`);
    }
  }
}

// --------------------------------------------------------------------------- //
// Entry point
// --------------------------------------------------------------------------- //

function parseArgs(argv) {
  const args = { root: process.cwd(), output: "", enforce: false };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--root") args.root = argv[++i];
    else if (a === "--output") args.output = argv[++i];
    else if (a === "--enforce") args.enforce = true;
    else if (a === "--help" || a === "-h") {
      console.log("Usage: sdk_audit.mjs [--root DIR] [--output FILE] [--enforce]");
      process.exit(0);
    }
  }
  return args;
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const enforce = args.enforce || ["1", "true", "yes"].includes((process.env.SDK_AUDIT_ENFORCE || "").toLowerCase());

  const checks = [...checkGit(args.root), ...(await checkCrates(args.root)), ...(await checkNpm())];
  const report = render(checks);
  emitAnnotations(checks, enforce);
  console.log(report);

  if (args.output) fs.writeFileSync(args.output, report + "\n");
  if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, report + "\n");

  const stale = checks.filter((c) => c.status === "behind" && c.enforcing);
  if (enforce && stale.length) {
    console.error(`\nSDK audit failed: ${stale.length} pinned SDK(s) behind upstream`);
    process.exit(1);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(2);
});