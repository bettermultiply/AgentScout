#!/usr/bin/env node
import fs from "node:fs";
import { pathToFileURL } from "node:url";
import { canonicalMessages, sessionContext, stable } from "./normalize.ts";
import type { CanonicalTurn } from "./normalize.ts";
import { reconstructDshBranches, resolveRunLedger } from "./recording.ts";
import type { Entry } from "./types.ts";
import { isMessage, isObject } from "./types.ts";

export interface EquivalenceResult {
  equivalent: boolean;
  preconditions_ok: boolean;
  precondition_failures: string[];
  divergences: string[];
  source_steps: number;
  replay_steps: number;
}

export function loadAuthorityTrace(runDir: string): CanonicalTurn[] {
  const { sessionFile, driver, events } = resolveRunLedger(runDir);
  if (driver === "dsh") {
    const { authorityBranch, fullChain } = reconstructDshBranches(sessionFile, events);
    return canonicalMessages(sessionContext(fullChain(authorityBranch), { includeNotifications: false }));
  }

  const rows: unknown[] = fs.readFileSync(sessionFile, "utf8")
    .split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line));
  for (const row of rows) {
    if (!isObject(row) || typeof row.type !== "string" || typeof row.id !== "string") throw Error("Invalid native session entry");
    if (row.parentId != null && typeof row.parentId !== "string") throw Error(`Invalid native parent ${row.id}`);
    if (row.type === "message" && !isMessage(row.message)) throw Error(`Invalid native message ${row.id}`);
  }
  const entries = (rows as Entry[]).filter(e => e.type !== "session");
  const byId = new Map(entries.map(e => [e.id, e]));
  if (byId.size !== entries.length || entries.some(e => !e.id)) throw Error("Missing or duplicate native session ID");

  // Prefer the latest persisted authority tip marker (including explicit null); fall back to the last message for minimal fixtures.
  const marker = [...entries].reverse().find(e => e.type === "custom" && e.customType === "authority" && e.data && "parentId" in e.data);
  const leafId = marker ? marker.data?.parentId : [...entries].reverse().find(e => e.type === "message")?.id;
  if (!leafId) return [];

  const chain: Entry[] = [];
  const seen = new Set<string>();
  let cursor: string | null | undefined = leafId;
  while (cursor) {
    if (seen.has(cursor)) throw Error(`Cyclic native history at ${cursor}`);
    seen.add(cursor);
    const e = byId.get(cursor);
    if (!e) throw Error(`Missing native parent ${cursor}`);
    chain.unshift(e);
    cursor = e.parentId;
  }

  // Promote notifications are internal speculation-bridge artifacts, not user-visible execution logic.
  return canonicalMessages(sessionContext(chain, { includeNotifications: false }));
}

export function compareRuns(sourceDir: string, replayDir: string, reportPath?: string): EquivalenceResult {
  const preconditionFailures: string[] = [];
  if (reportPath) {
    const raw: unknown = JSON.parse(fs.readFileSync(reportPath, "utf8"));
    if (!isObject(raw)) throw Error("Invalid replay report");
    const num = (k: string) => { if (typeof raw[k] !== "number" || !Number.isFinite(raw[k])) throw Error(`Invalid replay report: missing numeric ${k}`); return raw[k]; };
    if (num("misses") > 0) preconditionFailures.push(`replay misses=${num("misses")} (environment or tool output drift)`);
    if (num("exhausted") > 0) preconditionFailures.push(`replay exhausted=${num("exhausted")} (more requests than recorded)`);
    if (num("cancel_timeouts") > 0) preconditionFailures.push(`replay cancel_timeouts=${num("cancel_timeouts")}`);
    if (num("pending") > 0) preconditionFailures.push(`replay pending=${num("pending")} (in-flight requests did not settle)`);
    if (isObject(raw.ambiguous_keys) && Object.keys(raw.ambiguous_keys).length > 0) {
      preconditionFailures.push(`concurrent divergent replies for ${Object.keys(raw.ambiguous_keys).length} key(s)`);
    }
  }

  const source = loadAuthorityTrace(sourceDir);
  const replay = loadAuthorityTrace(replayDir);
  const divergences: string[] = [];
  const limit = Math.min(source.length, replay.length);
  for (let i = 0; i < limit; i++) {
    const a = stable(source[i]), b = stable(replay[i]);
    if (a !== b) divergences.push(`step ${i}: expected ${a}, got ${b}`);
  }
  if (source.length !== replay.length) {
    divergences.push(`step count mismatch: source=${source.length}, replay=${replay.length}`);
  }
  const preconditionsOk = preconditionFailures.length === 0;
  return {
    equivalent: preconditionsOk && divergences.length === 0,
    preconditions_ok: preconditionsOk,
    precondition_failures: preconditionFailures,
    divergences,
    source_steps: source.length,
    replay_steps: replay.length,
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [sourceDir, replayDir, reportPath] = process.argv.slice(2);
  if (!sourceDir || !replayDir) throw Error("usage: node tools/replay/compare.ts SOURCE_RUN REPLAY_RUN [REPLAY_REPORT]");
  const result = compareRuns(sourceDir, replayDir, reportPath);
  console.log(JSON.stringify(result, null, 2));
  process.exitCode = result.equivalent ? 0 : 1;
}
