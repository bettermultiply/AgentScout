#!/usr/bin/env node
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import { pathToFileURL } from "node:url";
import { loadRecording } from "./recording.ts";
import { contextKey, requestKey, stable } from "./normalize.ts";
import type { RecordingItem } from './types.ts';
import { isObject, isMessage, parseRecording } from './types.ts';
import type { AddressInfo } from 'node:net';

export interface ReplayOptions {
  reportPath?: string;
  requestLog?: string;
  onFailure?: (message: string) => void;
  cancelTimeoutMs?: number;
  replyDelayMs?: number;
}

interface InFlight {
  key: string;
  contextKey: string;
  matchedExact: boolean;
  index: number;
  promote: (newIndex: number) => void;
}

export function createReplayServer(recording: RecordingItem[], { reportPath, requestLog, onFailure = () => {}, cancelTimeoutMs = 30000, replyDelayMs = 500 }: ReplayOptions = {}) {
if (!Number.isFinite(cancelTimeoutMs) || cancelTimeoutMs <= 0) throw Error("cancelTimeoutMs must be positive and finite");
if (!Number.isFinite(replyDelayMs) || replyDelayMs < 0) throw Error("replyDelayMs must be non-negative and finite");
const used: boolean[] = new Array(recording.length).fill(false);
const counts = new Map<string, number>(), missingCounts = new Map<string, number>(), ambiguous = new Map<string, number>();
const inFlight = new Set<InFlight>();
let hits = 0, misses = 0, exhausted = 0, pending = 0, delivered = 0, cancelled = 0, cancelTimeouts = 0;

function selectSlot(key: string, ctxKey: string): { index: number; exact: boolean } {
  for (const exact of [true, false]) {
    for (const aborted of [false, true]) {
      const index = recording.findIndex((r, i) => !used[i] && r.key === key && (!exact || r.context_key === ctxKey) && (r.stopReason === "aborted") === aborted);
      if (index >= 0) return { index, exact };
    }
  }
  return { index: -1, exact: false };
}

function report() {
  const missing = Object.fromEntries(missingCounts);
  const unconsumed: Record<string, number> = {};
  recording.forEach((r, i) => {
    if (!used[i]) unconsumed[r.key] = (unconsumed[r.key] || 0) + 1;
  });
  const status = {
    total_requests: hits + misses + exhausted,
    hits, misses, exhausted, pending, delivered, cancelled,
    cancel_timeouts: cancelTimeouts,
    consumed: used.filter(Boolean).length,
    unconsumed: used.filter(x => !x).length,
    missing_keys: missing,
    unconsumed_keys: unconsumed,
    ambiguous_keys: Object.fromEntries(ambiguous),
    requests: Object.fromEntries(counts),
  };
  if (reportPath) fs.writeFileSync(reportPath, JSON.stringify(status, null, 2) + "\n");
  return status;
}

const server = http.createServer((req, res) => {
  if (req.method !== "POST" || !req.url?.endsWith("/chat/completions")) { res.writeHead(404); return res.end(); }
  req.setEncoding("utf8");
  let body = ""; req.on("data", c => body += c); req.on("end", () => {
    let json: unknown;
    try { json = JSON.parse(body); } catch { return fail(res, "invalid JSON"); }
    if (!isObject(json) || !Array.isArray(json.messages) || !json.messages.every(isMessage)) return fail(res, 'messages must be an array of messages');
    const key = requestKey(json.messages), ctxKey = contextKey(json.messages);
    if (requestLog) fs.appendFileSync(requestLog, JSON.stringify({ key, context_key: ctxKey, messages: json.messages }) + "\n");
    const { index, exact } = selectSlot(key, ctxKey);
    counts.set(key, (counts.get(key) || 0) + 1);
    if (index < 0) {
      if (recording.some(r => r.key === key)) exhausted++; else misses++;
      missingCounts.set(key, (missingCounts.get(key) || 0) + 1);
      report();
      return fail(res, `missing or exhausted replay key ${key}`);
    }
    hits++;
    used[index] = true;
    const initialItem = recording[index];
    if (initialItem.stopReason !== "aborted") {
      const sig = stable(initialItem.reply ?? []);
      const conflict = [...inFlight].some(f => {
        const other = recording[f.index];
        return f.key === key && other.stopReason !== "aborted" &&
          (!(exact && f.matchedExact) || f.contextKey === ctxKey) &&
          stable(other.reply ?? []) !== sig;
      });
      if (conflict) ambiguous.set(key, (ambiguous.get(key) || 0) + 1);
    }
    pending++;
    let timer: NodeJS.Timeout | undefined, settled = false;
    const entry: InFlight = {
      key,
      contextKey: ctxKey,
      matchedExact: exact,
      index,
      promote(newIndex: number) {
        if (settled) return;
        entry.index = newIndex;
        entry.matchedExact = recording[newIndex].context_key === entry.contextKey;
        schedule();
      },
    };
    inFlight.add(entry);
    const settle = () => {
      if (settled) return false;
      settled = true; clearTimeout(timer); pending--;
      inFlight.delete(entry);
      res.off("close", close);
      return true;
    };
    const releaseUndelivered = () => {
      const current = recording[entry.index];
      if (current.stopReason === "aborted") return;
      // If a concurrent request with compatible context is waiting on an aborted slot, hand off this undelivered reply.
      const waiter = [...inFlight].find(other =>
        other.key === key && recording[other.index].stopReason === "aborted" &&
        (current.context_key === undefined || other.contextKey === current.context_key || (!entry.matchedExact && !other.matchedExact)));
      if (waiter) { waiter.promote(entry.index); return; }
      // Otherwise release the undelivered reply back to the pool (and consume a compatible aborted slot if recorded).
      used[entry.index] = false;
      const abortedIdx = recording.findIndex((r, i) => !used[i] && r.key === key && r.stopReason === "aborted" &&
        (!entry.matchedExact || r.context_key === undefined || r.context_key === ctxKey));
      if (abortedIdx >= 0) used[abortedIdx] = true;
    };
    const close = () => {
      if (!settle()) return;
      releaseUndelivered();
      cancelled++;
      report();
    };
    const schedule = () => {
      clearTimeout(timer);
      const item = recording[entry.index];
      timer = setTimeout(() => {
        if (!settle()) return;
        if (res.destroyed) { releaseUndelivered(); cancelled++; report(); return; }
        if (item.stopReason === "aborted") {
          cancelTimeouts++; report();
          return fail(res, `replay cancellation timed out for key ${key} after ${cancelTimeoutMs}ms`, 504, "replay_cancel_timeout");
        }
        const reply = item.reply || [];
        delivered++;
        report();
        res.writeHead(200, {"content-type":"text/event-stream", "cache-control":"no-cache", connection:"keep-alive"});
        const id = "replay-" + crypto.randomBytes(6).toString("hex");
        let toolIndex = 0;
        for (const p of reply) {
          const delta = p.type === "text" ? {content:p.text} : {tool_calls:[{index:toolIndex++,id:p.id,type:"function",function:{name:p.name,arguments:JSON.stringify(p.arguments ?? {})}}]};
          res.write(`data: ${JSON.stringify({id,object:"chat.completion.chunk",created:0,model:json.model||"replay/fixture",choices:[{index:0,delta}]})}\n\n`);
        }
        const tool = reply.some(p => p.type === "toolCall");
        res.write(`data: ${JSON.stringify({id,object:"chat.completion.chunk",created:0,model:json.model||"replay/fixture",choices:[{index:0,delta:{},finish_reason:tool?"tool_calls":"stop"}]})}\n\ndata: [DONE]\n\n`); res.end();
      }, item.stopReason === "aborted" ? cancelTimeoutMs : replyDelayMs);
    };
    res.once("close", close);
    if (res.destroyed) { close(); return; }
    report();
    schedule();
  });
});
function fail(res: http.ServerResponse, message: string, status = 400, type = "replay_miss") { onFailure(message); if (res.destroyed) return; res.writeHead(status, {"content-type":"application/json"}); res.end(JSON.stringify({error:{type,message}})); }
return { server, report };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const source = process.argv[2];
  if (!source) throw Error("usage: node tools/replay/serve.ts SOURCE_RUN_OR_RECORDING [port]");
  const sourceStat = fs.statSync(source);
  const native = sourceStat.isDirectory();
  const reportPath = process.env.REPLAY_REPORT || (native ? undefined : path.basename(source) === "recording.json" ? path.join(path.dirname(source), "report.json") : `${source}.report.json`);
  if (!native && reportPath && fs.existsSync(reportPath)) {
    const reportStat = fs.statSync(reportPath);
    if (reportStat.dev === sourceStat.dev && reportStat.ino === sourceStat.ino) throw Error("Replay report must not overwrite the recording source");
  }
  const recording = native ? loadRecording(source).recording : parseRecording(JSON.parse(fs.readFileSync(source, "utf8")));
  const {server, report} = createReplayServer(recording, {
    reportPath,
    requestLog: process.env.REPLAY_REQUEST_LOG,
  });
  process.on("exit", report);
  for (const signal of ["SIGTERM", "SIGINT"]) process.on(signal, () => { report(); server.close(); server.closeAllConnections(); });
  server.listen(Number(process.argv[3] || process.env.PORT || 0), "127.0.0.1", () => console.log(`replay endpoint http://127.0.0.1:${(server.address() as AddressInfo).port}/v1`));
}
