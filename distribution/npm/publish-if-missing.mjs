#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import process from "node:process";
import { pathToFileURL } from "node:url";

const VERSION_RE = /^[0-9]+\.[0-9]+\.[0-9]+$/;
const USAGE =
  "usage: publish-if-missing.mjs --package-dir <dir> [--package-dir <dir> ...] --version <x.y.z> [--provenance true|false]";

// npm accepts a large package first and shows it to readers later. The delay
// has exceeded five minutes, so the wait is long and the checks become rarer.
const WAIT_LIMIT_MS = 40 * 60 * 1000;
const FIRST_DELAY_MS = 10 * 1000;
const MAX_DELAY_MS = 2 * 60 * 1000;
const TRANSIENT_RE =
  /\b(?:E429|E5\d\d|ETIMEDOUT|ECONNRESET|ECONNREFUSED|EAI_AGAIN|ENOTFOUND|ERR_SOCKET_TIMEOUT|EIDLETIMEOUT)\b/;

export function publishArgs(provenance = true) {
  const args = ["publish", "--access", "public"];
  if (provenance) args.push("--provenance");
  return args;
}

export function assertPackageVersion(packageVersion, requestedVersion) {
  if (packageVersion !== requestedVersion) {
    throw new Error(
      `package.json version ${JSON.stringify(packageVersion)} does not match requested ${requestedVersion}`,
    );
  }
}

export function classifyNpmView(result, requestedVersion) {
  if (result.status === 0) {
    let published;
    try {
      published = JSON.parse(result.stdout.trim());
    } catch (error) {
      throw new Error(`npm view returned invalid JSON: ${error.message}`);
    }
    if (published === requestedVersion) return "already-published";
    throw new Error(
      `npm view returned unexpected version ${JSON.stringify(published)} for ${requestedVersion}`,
    );
  }

  const diagnostic = `${result.stdout || ""}\n${result.stderr || ""}`;
  if (/\bE404\b|404 Not Found/.test(diagnostic)) return "missing";
  throw new Error(`npm view failed without a registry 404:\n${diagnostic.trim()}`);
}

// Decide what a finished `npm publish` means. A version that npm already holds
// is not an error: an earlier run uploaded it and it may still be processing.
export function classifyNpmPublish(result) {
  if (result.status === 0) return "uploaded";
  const diagnostic = `${result.stdout || ""}\n${result.stderr || ""}`;
  if (/previously (?:staged|published) version/i.test(diagnostic)) return "in-progress";
  return "failed";
}

function pause(milliseconds) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, milliseconds);
}

// Wait until every package is visible, under one shared deadline. `packages` is
// a list of { spec, query }. Network and server errors are retried until the
// deadline; every other registry error stops the wait at once.
export function waitForPackages(packages, requestedVersion, options = {}) {
  const attempts = options.attempts ?? Infinity;
  const limit = options.limitMs ?? WAIT_LIMIT_MS;
  const now = options.now ?? Date.now;
  const sleep = options.sleep ?? pause;
  const log = options.log ?? (() => {});
  const started = now();
  let pending = [...packages];
  let delay = FIRST_DELAY_MS;
  for (let attempt = 1; ; attempt += 1) {
    pending = pending.filter(({ spec, query }) => {
      const view = query();
      if (view.status !== 0 && TRANSIENT_RE.test(`${view.stdout || ""}\n${view.stderr || ""}`)) {
        log(`${spec}: registry check failed temporarily; trying again`);
        return true;
      }
      if (classifyNpmView(view, requestedVersion) !== "already-published") return true;
      log(`${spec} is visible in the public registry`);
      return false;
    });
    if (pending.length === 0) return;
    const left = limit - (now() - started);
    if (attempt >= attempts || left <= 0) {
      const names = pending.map(({ spec }) => spec).join(", ");
      throw new Error(
        `published version ${requestedVersion} did not become visible after ${attempt} checks: ${names}. ` +
          "npm may still be processing it; run this publisher again later.",
      );
    }
    const wait = Math.min(delay, left);
    log(`waiting for ${pending.length} package(s); next check in ${Math.ceil(wait / 1000)}s`);
    sleep(wait);
    delay = Math.min(delay * 2, MAX_DELAY_MS);
  }
}

export function waitForRegistryVersion(query, requestedVersion, options = {}) {
  waitForPackages([{ spec: "package", query }], requestedVersion, options);
}

function parseArgs(argv) {
  const options = { packageDirs: [] };
  for (let index = 0; index < argv.length; index += 2) {
    const flag = argv[index];
    const value = argv[index + 1];
    if (!flag?.startsWith("--") || value === undefined) throw new Error(USAGE);
    if (flag === "--package-dir") options.packageDirs.push(value);
    else options[flag.slice(2)] = value;
  }
  if (options.packageDirs.length === 0 || !VERSION_RE.test(options.version || "")) {
    throw new Error(USAGE);
  }
  if (
    options.provenance !== undefined &&
    options.provenance !== "true" &&
    options.provenance !== "false"
  ) {
    throw new Error("--provenance must be true or false");
  }
  return options;
}

function npm(args, cwd) {
  const result = spawnSync("npm", args, {
    cwd,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    stdio: ["inherit", "pipe", "pipe"],
  });
  if (result.error) throw result.error;
  return result;
}

function loadPackage(directory, version) {
  const cwd = path.resolve(directory);
  const { name, version: packageVersion } = JSON.parse(
    readFileSync(path.join(cwd, "package.json"), "utf8"),
  );
  if (typeof name !== "string" || name.length === 0) {
    throw new Error(`package.json has no package name: ${cwd}`);
  }
  assertPackageVersion(packageVersion, version);
  const spec = `${name}@${version}`;
  const query = () => npm(["view", spec, "version", "--json", "--prefer-online"], cwd);
  return { cwd, spec, query };
}

function upload({ cwd, spec, query }, version, provenance) {
  if (classifyNpmView(query(), version) === "already-published") {
    console.log(`${spec} already published; preserving immutable npm version`);
    return;
  }
  console.log(
    `${spec} is absent; publishing with public access${provenance ? " and provenance" : " (operator bootstrap without CI provenance)"}`,
  );
  const published = npm(publishArgs(provenance), cwd);
  process.stdout.write(published.stdout);
  process.stderr.write(published.stderr);
  const outcome = classifyNpmPublish(published);
  if (outcome === "failed") {
    throw new Error(`npm publish failed for ${spec} with exit ${published.status}`);
  }
  console.log(
    outcome === "uploaded"
      ? `${spec} uploaded`
      : `${spec} was uploaded by an earlier run; npm is still processing it`,
  );
}

// Upload every package, then wait once for all of them.
export function main(argv = process.argv.slice(2)) {
  const { packageDirs, version, provenance } = parseArgs(argv);
  // Read every manifest before the first upload.
  const packages = packageDirs.map((directory) => loadPackage(directory, version));
  for (const item of packages) upload(item, version, provenance !== "false");
  waitForPackages(packages, version, { log: console.log });
  return 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    process.exitCode = main();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 2;
  }
}
