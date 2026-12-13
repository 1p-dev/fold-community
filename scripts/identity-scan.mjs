#!/usr/bin/env node
// Identity / public-boundary scanner. No external dependencies.
//
// Companion to scripts/secret-scan.mjs. Finds operator/host/machine/tenant
// identifiers and stale private-boundary references that are not secrets.
//
// Two-layer rule model (keeps private values out of the public repository):
//   1. Public config (.identity-scan.json): structural patterns, boundary
//      exclusions (--public-only), and a reason-required allowlist.
//   2. Private rules (outside the tracked repo, never committed): exact
//      internal hostnames, server IPs, personal emails, surnames, customer
//      names, private repo names, and private space UUIDs. Loaded via
//      --rules <path>, IDENTITY_SCAN_RULES, or auto-discovered at
//      .local/identity-scan-rules.json or ~/.config/fold/identity-scan-rules.json.
//
// Usage:
//   node scripts/identity-scan.mjs                       scan staged added lines (hook default)
//   node scripts/identity-scan.mjs --all                 audit every tracked file
//   node scripts/identity-scan.mjs --all --public-only   audit public-bound tracked files only
//   node scripts/identity-scan.mjs --range <a>..<b>      scan added lines & commit messages in a range (CI)
//   node scripts/identity-scan.mjs --history [rev-spec]  scan all blobs & commits in history (default: --all)
//   node scripts/identity-scan.mjs --rules <file>        load extra private rules file (repeatable)
//   node scripts/identity-scan.mjs --require-private-rules  fail (exit 2) if no private rules file loaded
//   node scripts/identity-scan.mjs --paths <glob>        restrict file scanning to matching paths (repeatable)
//   node scripts/identity-scan.mjs --no-messages         skip commit message checks in --range/--history
//   node scripts/identity-scan.mjs --summary             print counts by category/rule/area only
//   node scripts/identity-scan.mjs --json                machine-readable JSON output
//   node scripts/identity-scan.mjs --show-values         print unmasked matched values (local use only)
//   node scripts/identity-scan.mjs --help

import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";

const WINDOW_SIZE = 4096;
const WINDOW_OVERLAP = 256;
const MAX_BLOB_BYTES = 5 * 1024 * 1024;
const BINARY_PROBE_BYTES = 8192;
const MIN_REASON_LENGTH = 8;
const INLINE_PRAGMA_RE = /identity-scan-ok:\s*\S.{7,}/i;

const DEFAULT_SKIP_GLOBS = [
  "**/package-lock.json",
  "**/pnpm-lock.yaml",
  "**/yarn.lock",
  "**/*.lock",
  "**/*.min.js",
  "**/*.map",
  "**/*.snap",
  ".identity-scan.json",
  ".secret-scan.json",
];

function printHelp() {
  console.log(
    [
      "identity-scan: block or audit internal identity, host, path, and private-boundary leaks.",
      "  --staged                  scan staged added lines (default, used by pre-commit hook)",
      "  --all                     audit every tracked file in the working tree",
      "  --public-only             skip paths marked privatePaths in .identity-scan.json",
      "  --range <a>..<b>          scan added lines and commit messages in a git range (CI)",
      "  --history [rev-spec]      scan every reachable blob and commit in git history (default: --all)",
      "  --rules <path>            load an external private rules JSON file (repeatable)",
      "  --no-default-private-rules  disable auto-loading .local/ and ~/.config/fold/ private rules",
      "  --require-private-rules   exit 2 if no external private rules file was loaded",
      "  --config <path>           use an alternate public config instead of .identity-scan.json",
      "  --paths <glob>            limit scanned files to matching glob (repeatable)",
      "  --no-messages             skip commit message and author metadata checks",
      "  --summary                 output summary counts instead of per-finding lines",
      "  --json                    output machine-readable JSON",
      "  --show-values             show unmasked match values (local use only; masked by default)",
      "  --exit-zero               exit 0 even when findings exist (reporting mode)",
      "  bypass (hook): IDENTITY_SCAN_DISABLE=1 git commit ...  (or git commit --no-verify)",
    ].join("\n"),
  );
}

function parseArgs(argv) {
  const opts = {
    mode: "staged",
    modeExplicit: false,
    range: null,
    historySpec: "--all",
    publicOnly: false,
    rulePaths: [],
    noDefaultPrivateRules: false,
    requirePrivateRules: false,
    configPath: null,
    pathFilters: [],
    noMessages: false,
    summary: false,
    json: false,
    showValues: false,
    exitZero: false,
    help: false,
  };

  const setMode = (mode) => {
    if (opts.modeExplicit && opts.mode !== mode) {
      throw new Error(`conflicting scan modes: --${opts.mode} and --${mode}`);
    }
    opts.mode = mode;
    opts.modeExplicit = true;
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      opts.help = true;
    } else if (arg === "--staged") {
      setMode("staged");
    } else if (arg === "--all") {
      setMode("all");
    } else if (arg === "--public-only") {
      opts.publicOnly = true;
    } else if (arg === "--no-default-private-rules") {
      opts.noDefaultPrivateRules = true;
    } else if (arg === "--require-private-rules") {
      opts.requirePrivateRules = true;
    } else if (arg === "--no-messages") {
      opts.noMessages = true;
    } else if (arg === "--summary") {
      opts.summary = true;
    } else if (arg === "--json") {
      opts.json = true;
    } else if (arg === "--show-values") {
      opts.showValues = true;
    } else if (arg === "--exit-zero") {
      opts.exitZero = true;
    } else if (arg === "--range" || arg.startsWith("--range=")) {
      setMode("range");
      const val = arg.startsWith("--range=") ? arg.slice(8) : (argv[++i] ?? "");
      if (!val || val.startsWith("-")) {
        throw new Error("--range needs a git range, e.g. --range origin/main..HEAD");
      }
      opts.range = val;
    } else if (arg === "--history" || arg.startsWith("--history=")) {
      setMode("history");
      if (arg.startsWith("--history=")) {
        const val = arg.slice(10);
        if (!val) {
          throw new Error("--history= needs a rev-list spec or omit '=' for --all");
        }
        opts.historySpec = val;
      } else if (i + 1 < argv.length && !argv[i + 1].startsWith("-")) {
        opts.historySpec = argv[++i];
      } else {
        opts.historySpec = "--all";
      }
    } else if (arg === "--rules" || arg.startsWith("--rules=")) {
      const val = arg.startsWith("--rules=") ? arg.slice(8) : (argv[++i] ?? "");
      if (!val || val.startsWith("-")) {
        throw new Error("--rules needs a path to a JSON rules file");
      }
      opts.rulePaths.push(val);
    } else if (arg === "--config" || arg.startsWith("--config=")) {
      const val = arg.startsWith("--config=") ? arg.slice(9) : (argv[++i] ?? "");
      if (!val || val.startsWith("-")) {
        throw new Error("--config needs a path to a JSON config file");
      }
      opts.configPath = val;
    } else if (arg === "--paths" || arg.startsWith("--paths=")) {
      const val = arg.startsWith("--paths=") ? arg.slice(8) : (argv[++i] ?? "");
      if (!val || val.startsWith("-")) {
        throw new Error("--paths needs a glob pattern");
      }
      for (const part of val.split(",")) {
        const trimmed = part.trim();
        if (trimmed) opts.pathFilters.push(trimmed);
      }
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }

  return opts;
}

function git(args, cwd) {
  return execFileSync("git", args, {
    cwd,
    encoding: "utf8",
    maxBuffer: 256 * 1024 * 1024,
  });
}

function globToRe(glob) {
  const normalized = glob.replace(/\\/g, "/");
  const re = normalized
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*\*\//g, " DSS ")
    .replace(/\*\*/g, " DS ")
    .replace(/\*/g, "[^/]*")
    .replace(/\?/g, "[^/]")
    .replace(/ DSS /g, "(?:.*/)?")
    .replace(/ DS /g, ".*");
  return new RegExp(`^${re}$`);
}

function escapeRegex(literal) {
  return literal.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function maskValue(value) {
  if (!value) return "***";
  if (value.length <= 4) return `${value[0]}${"*".repeat(Math.max(1, value.length - 1))}`;
  if (value.length <= 8) return `${value.slice(0, 2)}${"*".repeat(value.length - 2)}`;
  return `${value.slice(0, 2)}…****${value.slice(-2)}`;
}

function fingerprint(rel, ruleId, value) {
  return createHash("sha1").update(`${rel}:${ruleId}:${value}`).digest("hex").slice(0, 12);
}

function isBinaryBuffer(buf) {
  const len = Math.min(buf.length, BINARY_PROBE_BYTES);
  for (let i = 0; i < len; i += 1) {
    if (buf[i] === 0) return true;
  }
  return false;
}

function validateReason(entry, context) {
  if (!entry || typeof entry !== "object") {
    throw new Error(`${context}: expected an object with a non-empty "reason"`);
  }
  if (typeof entry.reason !== "string" || entry.reason.trim().length < MIN_REASON_LENGTH) {
    throw new Error(
      `${context}: every allowlist/skip entry must include a "reason" of at least ${MIN_REASON_LENGTH} characters`,
    );
  }
}

function compileRule(raw, sourceName, isPrivate) {
  if (!raw || typeof raw !== "object") {
    throw new Error(`${sourceName}: rule entry must be an object`);
  }
  if (typeof raw.id !== "string" || !raw.id.trim()) {
    throw new Error(`${sourceName}: rule is missing a non-empty "id"`);
  }
  const category = typeof raw.category === "string" && raw.category.trim() ? raw.category.trim() : raw.id;
  const label = typeof raw.label === "string" && raw.label.trim() ? raw.label.trim() : raw.id;

  let re;
  if (Array.isArray(raw.literals) && raw.literals.length > 0) {
    const cleanLiterals = raw.literals
      .filter((v) => typeof v === "string" && v.length > 0)
      .sort((a, b) => b.length - a.length);
    if (cleanLiterals.length === 0) {
      throw new Error(`${sourceName}: rule "${raw.id}" has empty literals`);
    }
    const alternation = cleanLiterals.map(escapeRegex).join("|");
    const wrapped = raw.wordBoundary === false ? `(?:${alternation})` : `\\b(?:${alternation})\\b`;
    const caseInsensitive = raw.caseInsensitive !== undefined ? Boolean(raw.caseInsensitive) : isPrivate;
    const flags = caseInsensitive ? "gi" : "g";
    re = new RegExp(wrapped, flags);
  } else if (typeof raw.pattern === "string" && raw.pattern.length > 0) {
    const rawFlags = typeof raw.flags === "string" ? raw.flags : "g";
    const flags = rawFlags.includes("g") ? rawFlags : `${rawFlags}g`;
    re = new RegExp(raw.pattern, flags);
  } else {
    throw new Error(`${sourceName}: rule "${raw.id}" must define "pattern" or non-empty "literals"`);
  }

  const excludeValuesCaseInsensitive = raw.excludeValuesCaseInsensitive !== false;
  const excludeValues = new Set(
    Array.isArray(raw.excludeValues)
      ? raw.excludeValues
          .filter((v) => typeof v === "string")
          .map((v) => (excludeValuesCaseInsensitive ? v.toLowerCase() : v))
      : [],
  );

  return {
    id: raw.id.trim(),
    category,
    label,
    re,
    group: typeof raw.group === "number" ? raw.group : 0,
    excludeValues,
    excludeValuesCaseInsensitive,
    pathRes: Array.isArray(raw.paths) && raw.paths.length > 0 ? raw.paths.map(globToRe) : null,
    excludePathRes:
      Array.isArray(raw.excludePaths) && raw.excludePaths.length > 0 ? raw.excludePaths.map(globToRe) : null,
    matchCommitMessages: Boolean(raw.matchCommitMessages),
    matchAuthorMeta: Boolean(raw.matchAuthorMeta),
    mask: raw.mask !== undefined ? Boolean(raw.mask) : true,
    isPrivate,
  };
}

function compileAllowlist(raw, sourceName) {
  const compiled = {
    files: [],
    strings: [],
    patterns: [],
    fingerprints: new Map(),
  };
  if (!raw || typeof raw !== "object") return compiled;

  if (Array.isArray(raw.files)) {
    for (let i = 0; i < raw.files.length; i += 1) {
      const entry = raw.files[i];
      validateReason(entry, `${sourceName}: allowlist.files[${i}]`);
      if (typeof entry.glob !== "string" || !entry.glob.trim()) {
        throw new Error(`${sourceName}: allowlist.files[${i}] is missing "glob"`);
      }
      compiled.files.push({
        re: globToRe(entry.glob.trim()),
        rules: Array.isArray(entry.rules) && entry.rules.length > 0 ? new Set(entry.rules) : null,
        reason: entry.reason.trim(),
      });
    }
  }

  if (Array.isArray(raw.strings)) {
    for (let i = 0; i < raw.strings.length; i += 1) {
      const entry = raw.strings[i];
      validateReason(entry, `${sourceName}: allowlist.strings[${i}]`);
      if (typeof entry.value !== "string" || !entry.value) {
        throw new Error(`${sourceName}: allowlist.strings[${i}] is missing "value"`);
      }
      const ci = Boolean(entry.caseInsensitive);
      compiled.strings.push({
        value: ci ? entry.value.toLowerCase() : entry.value,
        caseInsensitive: ci,
        rules: Array.isArray(entry.rules) && entry.rules.length > 0 ? new Set(entry.rules) : null,
        reason: entry.reason.trim(),
      });
    }
  }

  if (Array.isArray(raw.patterns)) {
    for (let i = 0; i < raw.patterns.length; i += 1) {
      const entry = raw.patterns[i];
      validateReason(entry, `${sourceName}: allowlist.patterns[${i}]`);
      if (typeof entry.pattern !== "string" || !entry.pattern) {
        throw new Error(`${sourceName}: allowlist.patterns[${i}] is missing "pattern"`);
      }
      if (!Array.isArray(entry.rules) || entry.rules.length === 0) {
        throw new Error(
          `${sourceName}: allowlist.patterns[${i}] must specify a non-empty "rules" array to prevent global wildcard bypass`,
        );
      }
      compiled.patterns.push({
        re: new RegExp(entry.pattern, typeof entry.flags === "string" ? entry.flags : ""),
        rules: new Set(entry.rules),
        reason: entry.reason.trim(),
      });
    }
  }

  if (Array.isArray(raw.fingerprints)) {
    for (let i = 0; i < raw.fingerprints.length; i += 1) {
      const entry = raw.fingerprints[i];
      validateReason(entry, `${sourceName}: allowlist.fingerprints[${i}]`);
      if (typeof entry.fingerprint !== "string" || !entry.fingerprint.trim()) {
        throw new Error(`${sourceName}: allowlist.fingerprints[${i}] is missing "fingerprint"`);
      }
      compiled.fingerprints.set(entry.fingerprint.trim(), entry.reason.trim());
    }
  }

  return compiled;
}

function mergeAllowlists(a, b) {
  const fingerprints = new Map(a.fingerprints);
  for (const [k, v] of b.fingerprints.entries()) {
    fingerprints.set(k, v);
  }
  return {
    files: [...a.files, ...b.files],
    strings: [...a.strings, ...b.strings],
    patterns: [...a.patterns, ...b.patterns],
    fingerprints,
  };
}

function discoverPrivateRulePaths(root, opts) {
  const candidates = [];
  const seen = new Set();
  const add = (p, explicit) => {
    const resolved = path.resolve(p);
    if (seen.has(resolved)) return;
    seen.add(resolved);
    candidates.push({ path: resolved, explicit });
  };

  for (const p of opts.rulePaths) {
    add(p, true);
  }

  if (process.env.IDENTITY_SCAN_RULES) {
    const sep = process.platform === "win32" ? ";" : ":";
    for (const part of process.env.IDENTITY_SCAN_RULES.split(sep)) {
      const trimmed = part.trim();
      if (trimmed) add(trimmed, true);
    }
  }

  if (!opts.noDefaultPrivateRules) {
    add(path.join(root, ".local", "identity-scan-rules.json"), false);
    // In a linked worktree, also check the shared repo root's .local/ folder.
    try {
      const commonDir = git(["rev-parse", "--git-common-dir"], root).trim();
      const absCommon = path.resolve(root, commonDir);
      if (path.basename(absCommon) === ".git") {
        add(path.join(path.dirname(absCommon), ".local", "identity-scan-rules.json"), false);
      }
    } catch {
      // Ignore if git common-dir lookup fails.
    }
    const home = os.homedir();
    if (home) {
      add(path.join(home, ".config", "fold", "identity-scan-rules.json"), false);
    }
  }

  const loaded = [];
  for (const c of candidates) {
    if (existsSync(c.path)) {
      loaded.push(c.path);
    } else if (c.explicit) {
      throw new Error(`private rules file not found: ${c.path}`);
    }
  }
  return loaded;
}

function loadScanner(root, opts) {
  const configPath = opts.configPath ? path.resolve(opts.configPath) : path.join(root, ".identity-scan.json");
  let publicConfig = { skipFiles: [], privatePaths: [], rules: [], allowlist: {} };
  if (existsSync(configPath)) {
    publicConfig = JSON.parse(readFileSync(configPath, "utf8"));
  } else if (opts.configPath) {
    throw new Error(`config file not found: ${configPath}`);
  }

  const skipGlobs = [...DEFAULT_SKIP_GLOBS];
  if (Array.isArray(publicConfig.skipFiles)) {
    for (let i = 0; i < publicConfig.skipFiles.length; i += 1) {
      const entry = publicConfig.skipFiles[i];
      if (typeof entry === "string") {
        throw new Error(`${configPath}: skipFiles[${i}] must be an object with "glob" and "reason"`);
      }
      validateReason(entry, `${configPath}: skipFiles[${i}]`);
      if (typeof entry.glob !== "string" || !entry.glob.trim()) {
        throw new Error(`${configPath}: skipFiles[${i}] is missing "glob"`);
      }
      skipGlobs.push(entry.glob.trim());
    }
  }

  const privateGlobs = [];
  if (Array.isArray(publicConfig.privatePaths)) {
    for (let i = 0; i < publicConfig.privatePaths.length; i += 1) {
      const entry = publicConfig.privatePaths[i];
      validateReason(entry, `${configPath}: privatePaths[${i}]`);
      if (typeof entry.glob !== "string" || !entry.glob.trim()) {
        throw new Error(`${configPath}: privatePaths[${i}] is missing "glob"`);
      }
      privateGlobs.push(entry.glob.trim());
    }
  }

  const rules = [];
  const seenRuleIds = new Set();
  const addRules = (rawRules, sourceName, isPrivate) => {
    if (!Array.isArray(rawRules)) return;
    for (const raw of rawRules) {
      const compiled = compileRule(raw, sourceName, isPrivate);
      if (seenRuleIds.has(compiled.id)) {
        throw new Error(`${sourceName}: duplicate rule id "${compiled.id}"`);
      }
      seenRuleIds.add(compiled.id);
      rules.push(compiled);
    }
  };

  addRules(publicConfig.rules, configPath, false);
  let allowlist = compileAllowlist(publicConfig.allowlist, configPath);

  const privateRuleFiles = discoverPrivateRulePaths(root, opts);
  if (opts.requirePrivateRules && privateRuleFiles.length === 0) {
    throw new Error(
      "no private rules file loaded (--require-private-rules); pass --rules <path> or set IDENTITY_SCAN_RULES",
    );
  }

  let privateRuleCount = 0;
  for (const privPath of privateRuleFiles) {
    const rawPriv = JSON.parse(readFileSync(privPath, "utf8"));
    if (!rawPriv || typeof rawPriv !== "object" || Array.isArray(rawPriv)) {
      throw new Error(`${privPath}: private rules file must be a JSON object`);
    }
    if (!Array.isArray(rawPriv.rules)) {
      throw new Error(`${privPath}: private rules file must define a "rules" array`);
    }
    const beforeCount = rules.length;
    addRules(rawPriv.rules, privPath, true);
    privateRuleCount += rules.length - beforeCount;
    if (rawPriv.allowlist) {
      allowlist = mergeAllowlists(allowlist, compileAllowlist(rawPriv.allowlist, privPath));
    }
    if (Array.isArray(rawPriv.privatePaths)) {
      for (let i = 0; i < rawPriv.privatePaths.length; i += 1) {
        const entry = rawPriv.privatePaths[i];
        validateReason(entry, `${privPath}: privatePaths[${i}]`);
        privateGlobs.push(entry.glob.trim());
      }
    }
  }

  if (opts.requirePrivateRules && privateRuleCount === 0) {
    throw new Error("private rules files compiled zero rules (--require-private-rules); refusing vacuous scan");
  }

  const skipRes = skipGlobs.map(globToRe);
  const privateRes = privateGlobs.map(globToRe);
  const pathFilterRes = opts.pathFilters.length > 0 ? opts.pathFilters.map(globToRe) : null;

  function shouldSkipFile(rel) {
    const norm = rel.replace(/\\/g, "/");
    if (skipRes.some((re) => re.test(norm))) return true;
    if (opts.publicOnly && privateRes.some((re) => re.test(norm))) return true;
    if (pathFilterRes && !pathFilterRes.some((re) => re.test(norm))) return true;
    return false;
  }

  function isAllowlisted(rel, ruleId, value, fp) {
    if (allowlist.fingerprints.has(fp)) return true;
    for (const entry of allowlist.files) {
      if (entry.rules && !entry.rules.has(ruleId)) continue;
      if (entry.re.test(rel)) return true;
    }
    const lowerVal = value.toLowerCase();
    for (const entry of allowlist.strings) {
      if (entry.rules && !entry.rules.has(ruleId)) continue;
      if (entry.caseInsensitive ? lowerVal === entry.value : value === entry.value) return true;
    }
    for (const entry of allowlist.patterns) {
      if (entry.rules && !entry.rules.has(ruleId)) continue;
      if (entry.re.test(value)) return true;
    }
    return false;
  }

  function scanLine(rel, lineNo, text, targetKind = "file") {
    if (!text) return [];
    const hasInlinePragma = targetKind === "file" && INLINE_PRAGMA_RE.test(text);
    const normRel = rel.replace(/\\/g, "/");
    const findings = [];

    // Scan long lines in overlapping windows so literals hidden past 5,000 chars
    // cannot bypass the scanner while keeping regex evaluation linear.
    const windows = [];
    if (text.length <= WINDOW_SIZE) {
      windows.push({ offset: 0, slice: text });
    } else {
      const step = WINDOW_SIZE - WINDOW_OVERLAP;
      for (let offset = 0; offset < text.length; offset += step) {
        windows.push({ offset, slice: text.slice(offset, offset + WINDOW_SIZE) });
        if (offset + WINDOW_SIZE >= text.length) break;
      }
    }

    for (const rule of rules) {
      // Inline pragmas require a reason and never bypass private literal rules.
      if (hasInlinePragma && !rule.isPrivate) continue;
      if (targetKind === "commit-message" && !rule.matchCommitMessages) continue;
      if (targetKind === "commit-author" && !rule.matchAuthorMeta) continue;
      if (targetKind === "file") {
        if (rule.pathRes && !rule.pathRes.some((re) => re.test(normRel))) continue;
        if (rule.excludePathRes && rule.excludePathRes.some((re) => re.test(normRel))) continue;
      }

      const seenOffsets = windows.length > 1 ? new Set() : null;
      for (const win of windows) {
        rule.re.lastIndex = 0;
        let match;
        while ((match = rule.re.exec(win.slice)) !== null) {
          const value = rule.group > 0 ? match[rule.group] : match[0];
          if (!value) {
            if (match[0].length === 0) rule.re.lastIndex += 1;
            continue;
          }
          if (seenOffsets) {
            const absPos = win.offset + match.index;
            if (seenOffsets.has(absPos)) continue;
            seenOffsets.add(absPos);
          }
          const checkVal = rule.excludeValuesCaseInsensitive ? value.toLowerCase() : value;
          if (rule.excludeValues.has(checkVal)) continue;

          const fp = fingerprint(normRel, rule.id, value);
          if (isAllowlisted(normRel, rule.id, value, fp)) continue;

          findings.push({
            rel: normRel,
            lineNo,
            ruleId: rule.id,
            category: rule.category,
            label: rule.label,
            value,
            masked: rule.mask,
            fp,
            targetKind,
          });
        }
      }
    }

    return findings;
  }

  return {
    rules,
    privateRuleFiles,
    shouldSkipFile,
    scanLine,
  };
}

function scanDiffText(diff, scanner, meta = {}) {
  const findings = [];
  let rel = null;
  let newLine = 0;

  for (const raw of diff.split("\n")) {
    if (raw.startsWith("+++ ")) {
      const p = raw.slice(4);
      rel = p === "/dev/null" ? null : p.replace(/^b\//, "");
      continue;
    }
    if (raw.startsWith("@@")) {
      const m = /\+(\d+)/.exec(raw);
      newLine = m ? parseInt(m[1], 10) : 0;
      continue;
    }
    if (!rel || scanner.shouldSkipFile(rel)) continue;
    if (raw.startsWith("+") && !raw.startsWith("+++")) {
      for (const f of scanner.scanLine(rel, newLine, raw.slice(1), "file")) {
        findings.push({ ...f, ...meta });
      }
      newLine += 1;
    } else if (raw.startsWith(" ")) {
      newLine += 1;
    }
  }

  return findings;
}

function scanStaged(root, scanner) {
  const diff = git(["diff", "--cached", "--no-renames", "-U0", "--no-color", "--diff-filter=ACMR"], root);
  const findings = scanDiffText(diff, scanner);
  return { findings, stats: { filesScanned: null, commitsScanned: 0, blobsScanned: 0 } };
}

function scanAll(root, scanner) {
  const files = git(["ls-files"], root).split("\n").filter(Boolean);
  const findings = [];
  let filesScanned = 0;

  for (const rel of files) {
    if (scanner.shouldSkipFile(rel)) continue;
    let buf;
    try {
      buf = readFileSync(path.join(root, rel));
    } catch {
      continue;
    }
    if (buf.length > MAX_BLOB_BYTES || isBinaryBuffer(buf)) continue;
    filesScanned += 1;
    const lines = buf.toString("utf8").split("\n");
    for (let i = 0; i < lines.length; i += 1) {
      findings.push(...scanner.scanLine(rel, i + 1, lines[i], "file"));
    }
  }

  return { findings, stats: { filesScanned, commitsScanned: 0, blobsScanned: 0 } };
}

function scanCommitMeta(sha, authorLine, committerLine, body, scanner) {
  const findings = [];
  const shortSha = sha.slice(0, 12);
  for (const f of scanner.scanLine("<commit-author>", 1, authorLine, "commit-author")) {
    findings.push({ ...f, commit: shortSha });
  }
  if (committerLine !== authorLine) {
    for (const f of scanner.scanLine("<commit-committer>", 1, committerLine, "commit-author")) {
      findings.push({ ...f, commit: shortSha });
    }
  }
  const lines = body.split("\n");
  for (let i = 0; i < lines.length; i += 1) {
    for (const f of scanner.scanLine("<commit-message>", i + 1, lines[i], "commit-message")) {
      findings.push({ ...f, commit: shortSha });
    }
  }
  return findings;
}

function scanRange(root, scanner, opts) {
  let diffLog;
  let mergeDiffLog;
  try {
    // Scan every non-merge commit individually (catches add-then-remove) with
    // --no-renames so a file moved from a privatePath to a public path is scanned whole.
    diffLog = git(
      [
        "log",
        "--no-merges",
        "--no-renames",
        "-p",
        "-U0",
        "--no-color",
        "--no-ext-diff",
        "--diff-filter=ACMR",
        "--format=%x00%H",
        opts.range,
        "--",
      ],
      root,
    );
    // Also scan merge commits against their first parent so lines introduced
    // during merge conflict resolution cannot bypass the range check.
    mergeDiffLog = git(
      [
        "log",
        "--merges",
        "--diff-merges=first-parent",
        "--no-renames",
        "-p",
        "-U0",
        "--no-color",
        "--no-ext-diff",
        "--diff-filter=ACMR",
        "--format=%x00%H",
        opts.range,
        "--",
      ],
      root,
    );
  } catch (err) {
    throw new Error(`git cannot read range "${opts.range}": ${err.message.split("\n")[0]}`);
  }

  const findings = [];
  const seenCommits = new Set();
  for (const logText of [diffLog, mergeDiffLog]) {
    for (const chunk of logText.split("\0").filter(Boolean)) {
      const nl = chunk.indexOf("\n");
      const sha = (nl === -1 ? chunk : chunk.slice(0, nl)).trim();
      seenCommits.add(sha);
      const diff = nl === -1 ? "" : chunk.slice(nl + 1);
      findings.push(...scanDiffText(diff, scanner, { commit: sha.slice(0, 12) }));
    }
  }

  let commitsScanned = seenCommits.size;
  if (!opts.noMessages) {
    const msgLog = git(["log", "--format=%x00%H%x1f%an <%ae>%x1f%cn <%ce>%x1f%B", opts.range], root);
    const records = msgLog.split("\0").filter(Boolean);
    commitsScanned = Math.max(commitsScanned, records.length);
    for (const rec of records) {
      const parts = rec.split("\x1f");
      if (parts.length < 4) continue;
      const [sha, author, committer, ...rest] = parts;
      findings.push(...scanCommitMeta(sha.trim(), author, committer, rest.join("\x1f"), scanner));
    }
  }

  return { findings, stats: { filesScanned: null, commitsScanned, blobsScanned: 0 } };
}

function runStreamingCommits(root, spec, scanner) {
  return new Promise((resolve, reject) => {
    const findings = [];
    let commitsScanned = 0;
    const child = spawn("git", ["log", "--format=%x00%H%x1f%an <%ae>%x1f%cn <%ce>%x1f%B", spec], {
      cwd: root,
      stdio: ["ignore", "pipe", "pipe"],
    });

    let carry = "";
    let stderr = "";
    const flushRecord = (rec) => {
      if (!rec) return;
      const parts = rec.split("\x1f");
      if (parts.length < 4) return;
      commitsScanned += 1;
      const [sha, author, committer, ...rest] = parts;
      findings.push(...scanCommitMeta(sha.trim(), author, committer, rest.join("\x1f"), scanner));
    };

    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      const combined = carry + chunk;
      const parts = combined.split("\0");
      carry = parts.pop() ?? "";
      for (const rec of parts) flushRecord(rec);
    });
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.on("error", reject);
    child.on("close", (code) => {
      if (code !== 0) {
        reject(new Error(`git log failed for "${spec}": ${stderr.trim().split("\n")[0]}`));
        return;
      }
      flushRecord(carry);
      resolve({ findings, commitsScanned });
    });
  });
}

function collectHistoryObjects(root, spec, scanner) {
  return new Promise((resolve, reject) => {
    const oidToPath = new Map();
    // Walk raw diff entries across every commit (including root and merge commits)
    // with --no-renames and NUL separation so a blob that appears at both a
    // privatePath and a public path is still recorded under its public path.
    const child = spawn(
      "git",
      ["log", "--root", "-m", "--no-renames", "--diff-filter=AM", "--raw", "--no-abbrev", "-z", "--format=", spec],
      {
        cwd: root,
        stdio: ["ignore", "pipe", "pipe"],
      },
    );

    let carry = "";
    let pendingOid = null;
    let stderr = "";

    const handlePart = (part) => {
      if (!part) return;
      if (pendingOid === null) {
        const trimmed = part.replace(/^\n+/, "");
        if (!trimmed.startsWith(":")) return;
        const fields = trimmed.split(" ");
        if (fields.length < 5) return;
        const newMode = fields[1];
        const newOid = fields[3];
        // Regular files only (skip submodules 160000 and trees 040000).
        if (!newMode.startsWith("100") || /^0+$/.test(newOid)) {
          pendingOid = "";
        } else {
          pendingOid = newOid;
        }
        return;
      }

      const oid = pendingOid;
      pendingOid = null;
      const rel = part;
      if (!oid || !rel || oidToPath.has(oid)) return;
      if (scanner.shouldSkipFile(rel)) return;
      oidToPath.set(oid, rel);
    };

    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      const combined = carry + chunk;
      const parts = combined.split("\0");
      carry = parts.pop() ?? "";
      for (const part of parts) handlePart(part);
    });
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.on("error", reject);
    child.on("close", (code) => {
      if (code !== 0) {
        reject(new Error(`git log --raw failed for "${spec}": ${stderr.trim().split("\n")[0]}`));
        return;
      }
      handlePart(carry);
      resolve(oidToPath);
    });
  });
}

function scanHistoryBlobs(root, oidToPath, scanner) {
  return new Promise((resolve, reject) => {
    if (oidToPath.size === 0) {
      resolve({ findings: [], blobsScanned: 0 });
      return;
    }

    const findings = [];
    let blobsScanned = 0;
    const child = spawn("git", ["cat-file", "--batch"], {
      cwd: root,
      stdio: ["pipe", "pipe", "pipe"],
    });

    let stderr = "";
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });

    // Incremental parser for git cat-file --batch protocol:
    //   <oid> <type> <size>\n<size bytes>\n
    //   or <oid> missing\n
    let buf = Buffer.alloc(0);
    let state = "header";
    let curOid = "";
    let curType = "";
    let curSize = 0;

    const processBuffer = () => {
      while (true) {
        if (state === "header") {
          const nl = buf.indexOf(0x0a);
          if (nl === -1) return;
          const header = buf.subarray(0, nl).toString("utf8");
          buf = buf.subarray(nl + 1);
          const parts = header.split(" ");
          if (parts.length < 3) {
            // missing / ambiguous
            continue;
          }
          curOid = parts[0];
          curType = parts[1];
          curSize = parseInt(parts[2], 10);
          state = "body";
        }

        if (state === "body") {
          // Need curSize bytes + trailing LF (1 byte).
          if (buf.length < curSize + 1) return;
          const body = buf.subarray(0, curSize);
          buf = buf.subarray(curSize + 1);
          state = "header";

          if (curType !== "blob") continue;
          if (body.length > MAX_BLOB_BYTES || isBinaryBuffer(body)) continue;

          const rel = oidToPath.get(curOid) ?? curOid;
          blobsScanned += 1;
          const lines = body.toString("utf8").split("\n");
          for (let i = 0; i < lines.length; i += 1) {
            for (const f of scanner.scanLine(rel, i + 1, lines[i], "file")) {
              findings.push({ ...f, blob: curOid.slice(0, 12) });
            }
          }
        }
      }
    };

    child.stdout.on("data", (chunk) => {
      buf = buf.length === 0 ? chunk : Buffer.concat([buf, chunk]);
      processBuffer();
    });

    child.on("error", reject);
    child.on("close", (code) => {
      if (code !== 0) {
        reject(new Error(`git cat-file --batch failed: ${stderr.trim().split("\n")[0]}`));
        return;
      }
      resolve({ findings, blobsScanned });
    });

    // Feed OIDs in chunks respecting backpressure.
    const oids = Array.from(oidToPath.keys());
    let idx = 0;
    const writeNext = () => {
      while (idx < oids.length) {
        const chunk = `${oids.slice(idx, idx + 1000).join("\n")}\n`;
        idx += 1000;
        if (!child.stdin.write(chunk)) {
          child.stdin.once("drain", writeNext);
          return;
        }
      }
      child.stdin.end();
    };
    writeNext();
  });
}

async function scanHistory(root, scanner, opts) {
  const findings = [];
  let commitsScanned = 0;

  if (!opts.noMessages) {
    const commitRes = await runStreamingCommits(root, opts.historySpec, scanner);
    findings.push(...commitRes.findings);
    commitsScanned = commitRes.commitsScanned;
  }

  const oidToPath = await collectHistoryObjects(root, opts.historySpec, scanner);
  const blobRes = await scanHistoryBlobs(root, oidToPath, scanner);
  findings.push(...blobRes.findings);

  return {
    findings,
    stats: {
      filesScanned: null,
      commitsScanned,
      blobsScanned: blobRes.blobsScanned,
    },
  };
}

function topArea(rel) {
  if (rel.startsWith("<")) return rel;
  const parts = rel.split("/");
  if (parts.length === 1) return "(root)";
  if (parts[0] === "runtime" && parts[1] === "extensions" && parts[2]) {
    return `runtime/extensions/${parts[2]}`;
  }
  if (parts[0] === "runtime" && parts[1] === "assets" && parts[2]) {
    return `runtime/assets/${parts[2]}`;
  }
  return parts[0];
}

function summarize(findings) {
  const byCategory = Object.create(null);
  const byRule = Object.create(null);
  const byArea = Object.create(null);
  const filesByCategory = Object.create(null);
  const uniqueFiles = new Set();

  for (const f of findings) {
    byCategory[f.category] = (byCategory[f.category] || 0) + 1;
    byRule[f.ruleId] = (byRule[f.ruleId] || 0) + 1;
    const area = topArea(f.rel);
    byArea[area] = (byArea[area] || 0) + 1;
    if (!f.rel.startsWith("<")) {
      uniqueFiles.add(f.rel);
      if (!filesByCategory[f.category]) filesByCategory[f.category] = new Set();
      filesByCategory[f.category].add(f.rel);
    }
  }

  const uniqueFilesByCategory = Object.create(null);
  for (const [k, s] of Object.entries(filesByCategory)) {
    uniqueFilesByCategory[k] = s.size;
  }

  return {
    totalFindings: findings.length,
    uniqueFiles: uniqueFiles.size,
    byCategory,
    uniqueFilesByCategory,
    byRule,
    byArea,
  };
}

async function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`identity-scan: ${err.message}`);
    process.exit(2);
  }

  if (opts.help) {
    printHelp();
    process.exit(0);
  }

  let root;
  try {
    root = git(["rev-parse", "--show-toplevel"], process.cwd()).trim();
  } catch (err) {
    console.error(`identity-scan: not inside a git repository (${err.message.split("\n")[0]})`);
    process.exit(2);
  }

  let scanner;
  try {
    scanner = loadScanner(root, opts);
  } catch (err) {
    console.error(`identity-scan: config error: ${err.message}`);
    process.exit(2);
  }

  let result;
  try {
    if (opts.mode === "staged") {
      result = scanStaged(root, scanner);
    } else if (opts.mode === "all") {
      result = scanAll(root, scanner);
    } else if (opts.mode === "range") {
      result = scanRange(root, scanner, opts);
    } else if (opts.mode === "history") {
      result = await scanHistory(root, scanner, opts);
    } else {
      throw new Error(`unsupported mode: ${opts.mode}`);
    }
  } catch (err) {
    console.error(`identity-scan: ${err.message}`);
    process.exit(2);
  }

  const { findings, stats } = result;
  const summary = summarize(findings);

  if (opts.json) {
    const payload = {
      mode: opts.mode,
      publicOnly: opts.publicOnly,
      privateRulesLoaded: scanner.privateRuleFiles.length,
      stats,
      summary,
      ...(opts.summary
        ? {}
        : {
            findings: findings.map((f) => ({
              rel: f.rel,
              lineNo: f.lineNo,
              ruleId: f.ruleId,
              category: f.category,
              label: f.label,
              value: opts.showValues || !f.masked ? f.value : maskValue(f.value),
              fp: f.fp,
              ...(f.commit ? { commit: f.commit } : {}),
              ...(f.blob ? { blob: f.blob } : {}),
            })),
          }),
    };
    console.log(JSON.stringify(payload, null, 2));
    process.exitCode = findings.length === 0 || opts.exitZero ? 0 : 1;
    return;
  }

  if (opts.mode === "range") {
    console.log(`identity-scan: ${stats.commitsScanned} commit(s) scanned in ${opts.range}`);
  } else if (opts.mode === "history") {
    console.log(
      `identity-scan: ${stats.commitsScanned} commit(s) and ${stats.blobsScanned} unique blob(s) scanned in ${opts.historySpec}`,
    );
  } else if (opts.mode === "all") {
    console.log(
      `identity-scan: ${stats.filesScanned} file(s) scanned${opts.publicOnly ? " (public-only)" : ""} (private rule files: ${scanner.privateRuleFiles.length})`,
    );
  }

  if (findings.length === 0) {
    process.exitCode = 0;
    return;
  }

  const out = opts.summary ? console.log : console.error;
  if (!opts.summary) {
    const header =
      opts.mode === "staged"
        ? "\nX  identity-scan blocked this commit\n"
        : `\nX  identity-scan found ${findings.length} finding(s) (${opts.mode})\n`;
    out(header);
    for (const f of findings) {
      const shown = opts.showValues || !f.masked ? f.value : maskValue(f.value);
      const prefix = f.commit ? `${f.commit} ` : f.blob ? `${f.blob} ` : "";
      out(`  ${prefix}${f.rel}:${f.lineNo}  [${f.ruleId}: ${f.label}]`);
      out(`      ${shown}   fingerprint=${f.fp}`);
    }
    out("");
  }

  out(`Summary: ${summary.totalFindings} finding(s) across ${summary.uniqueFiles} file(s)`);
  out("  By category:");
  for (const [k, v] of Object.entries(summary.byCategory).sort((a, b) => b[1] - a[1])) {
    const fc = summary.uniqueFilesByCategory[k] ?? 0;
    out(`    ${k}: ${v} (${fc} file(s))`);
  }
  out("  By area:");
  for (const [k, v] of Object.entries(summary.byArea).sort((a, b) => b[1] - a[1])) {
    out(`    ${k}: ${v}`);
  }

  if (!opts.summary) {
    out("\nTo allow a legitimate synthetic fixture or placeholder, pick one:");
    out("  - add `identity-scan-ok: <reason>` to the offending line");
    out("  - add a reason-bearing entry to allowlist in .identity-scan.json");
    out("\nEmergency bypass (avoid): IDENTITY_SCAN_DISABLE=1 git commit ...  or  git commit --no-verify\n");
  }

  process.exitCode = opts.exitZero ? 0 : 1;
}

main().catch((err) => {
  console.error(`identity-scan: unexpected error: ${err?.stack || err}`);
  process.exit(2);
});
