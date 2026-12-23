import fs from "node:fs";
import path from "node:path";
import { contextKey, requestKey, replyParts, sessionContext } from "./normalize.ts";
import type { ContentPart, Entry, Message, RecordingItem } from "./types.ts";
import { isObject, isMessage } from "./types.ts";

interface Observation {
  event?: string;
  chance_id?: string;
  parent_branch_id?: string;
  operation_id?: string;
  tool_name?: string;
  branch_id?: string;
  role?: string;
  speculation_kind?: string;
  previous_authority?: string;
}

interface SessionReference {
  file?: string;
  driver?: string;
}

export interface Event {
  observation?: Observation;
  message?: string;
  driver?: string;
  session?: SessionReference;
  branch_id: string;
  session_entry_id: string;
  entry?: unknown;
  parent?: string;
  fork_at?: number;
  chance_id: string;
  operation?: string;
  status?: string;
  command_id?: string;
  action_kind?: string;
}

export interface ResolvedRunLedger {
  sessionFile: string;
  sessionFiles: string[];
  driver: string;
  events: Event[];
}

export function readJsonLines(file: string): unknown[] {
  return fs.readFileSync(file, "utf8").split(/\r?\n/).filter(line => line.trim()).map(line => JSON.parse(line));
}

export function resolveRunLedger(runDir: string): ResolvedRunLedger;
export function resolveRunLedger(runDir: string, optionalSession: true): Omit<ResolvedRunLedger, "sessionFile"> & { sessionFile?: string };
export function resolveRunLedger(runDir: string, optionalSession = false): Omit<ResolvedRunLedger, "sessionFile"> & { sessionFile?: string } {
  const eventRows = readJsonLines(path.join(runDir, "events.jsonl"));
  let driver = "pi";
  let sessionFile: string | undefined;
  const sessionFiles = new Set<string>();
  for (const row of eventRows) {
    if (!isObject(row)) throw Error("Invalid native event");
    if (row.observation !== undefined && !isObject(row.observation)) throw Error("Invalid native observation");
    if (row.message === "run_metadata" && typeof row.driver === "string" && row.driver) {
      driver = row.driver;
    }
    if ((row.message === "agent_ready" || row.message === "agent_released") && isObject(row.session)) {
      if (typeof row.session.driver === "string" && row.session.driver) driver = row.session.driver;
      if (typeof row.session.file === "string" && row.session.file) {
        sessionFile = path.resolve(runDir, row.session.file);
        sessionFiles.add(sessionFile);
      }
    }
  }
  if (!sessionFile && !optionalSession) throw Error(`Missing session.file reference in ${path.join(runDir, "events.jsonl")}`);
  return { sessionFile, sessionFiles: [...sessionFiles], driver, events: eventRows as unknown as Event[] };
}

function parseDshArgs(raw: unknown): unknown {
  if (typeof raw !== "string") return raw ?? {};
  try { return JSON.parse(raw); } catch { return raw; }
}

function normalizeDshTranscriptEntry(raw: unknown, id: string): Entry | null {
  if (!isObject(raw) || typeof raw.role !== "string") return null;
  if (raw.role === "user") {
    const source = isObject(raw.source) ? raw.source : undefined;
    const content = typeof raw.content === "string" || Array.isArray(raw.content)
      ? (raw.content as string | ContentPart[])
      : [];
    if (source?.kind === "plugin:ascout-notification") {
      return { type: "custom_message", id, customType: "notification", content };
    }
    if (source?.kind && source.kind !== "user") return null;
    return { type: "message", id, message: { role: "user", content } };
  }
  if (raw.role === "assistant") {
    const parts: ContentPart[] = [];
    if (typeof raw.content === "string") {
      parts.push({ type: "text", text: raw.content });
    } else if (Array.isArray(raw.content)) {
      for (const item of raw.content) {
        if (!isObject(item)) continue;
        if (item.type === "tool-call" || item.type === "toolCall") {
          parts.push({
            type: "toolCall",
            id: typeof item.id === "string" ? item.id : undefined,
            name: typeof item.name === "string" ? item.name : undefined,
            arguments: parseDshArgs(item.arguments),
          });
        } else if (item.type === "text" && typeof item.text === "string") {
          parts.push({ type: "text", text: item.text });
        }
      }
    }
    const msg: Message = {
      role: "assistant",
      content: parts,
      stopReason: typeof raw.stopReason === "string" ? raw.stopReason : undefined,
      errorMessage: typeof raw.errorMessage === "string" ? raw.errorMessage : undefined,
    };
    return { type: "message", id, message: msg };
  }
  if (raw.role === "tool" || raw.role === "toolResult") {
    const source = isObject(raw.source) ? raw.source : undefined;
    const callId = typeof source?.callId === "string" ? source.callId
      : typeof raw.toolCallId === "string" ? raw.toolCallId
      : typeof raw.tool_call_id === "string" ? raw.tool_call_id : undefined;
    const content = typeof raw.content === "string" || Array.isArray(raw.content)
      ? (raw.content as string | ContentPart[])
      : [];
    return {
      type: "message",
      id,
      message: {
        role: "toolResult",
        toolCallId: callId,
        toolName: typeof raw.toolName === "string" ? raw.toolName : undefined,
        content,
      },
    };
  }
  return null;
}

export function reconstructDshBranches(sessionFile: string, events: Event[]) {
  if (!fs.existsSync(sessionFile)) throw Error(`Missing native dsh session file ${sessionFile}`);
  const branches = new Map<string, { parent?: string; forkCount: number }>();
  const transcripts = new Map<string, Entry[]>();
  const seenPerBranch = new Map<string, Set<string>>();
  let authorityBranch = "authority";

  for (const e of events) {
    if (e.observation?.event === "branch_created" && e.observation.branch_id) {
      const bid = e.observation.branch_id;
      const parent = e.observation.parent_branch_id;
      const forkCount = parent ? (transcripts.get(parent)?.length ?? 0) : 0;
      branches.set(bid, { parent, forkCount });
      if (e.observation.role === "authority") authorityBranch = bid;
    } else if (e.message === "candidate_created" && e.branch_id) {
      const existing = branches.get(e.branch_id);
      const parentLen = e.parent ? (transcripts.get(e.parent)?.length ?? 0) : 0;
      const forkCount = typeof e.fork_at === "number" ? Math.min(e.fork_at, parentLen) : parentLen;
      if (!existing) branches.set(e.branch_id, { parent: e.parent, forkCount });
    } else if (e.observation?.event === "authority_changed" && e.observation.branch_id) {
      authorityBranch = e.observation.branch_id;
    } else if (e.message === "transcript" && e.branch_id && e.entry !== undefined) {
      let seen = seenPerBranch.get(e.branch_id);
      if (!seen) { seen = new Set(); seenPerBranch.set(e.branch_id, seen); }
      const rawId = e.session_entry_id ? `${e.branch_id}:${e.session_entry_id}` : `${e.branch_id}#${seen.size}`;
      if (e.session_entry_id && seen.has(e.session_entry_id)) continue;
      if (e.session_entry_id) seen.add(e.session_entry_id);
      const normalized = normalizeDshTranscriptEntry(e.entry, rawId);
      if (!normalized) continue;
      const list = transcripts.get(e.branch_id) ?? [];
      list.push(normalized);
      transcripts.set(e.branch_id, list);
    }
  }

  function fullChain(branchId: string, visiting = new Set<string>()): Entry[] {
    if (visiting.has(branchId)) throw Error(`Cyclic branch ancestry at ${branchId}`);
    visiting.add(branchId);
    const meta = branches.get(branchId);
    const own = transcripts.get(branchId) ?? [];
    if (!meta?.parent) return [...own];
    const parentOwn = transcripts.get(meta.parent) ?? [];
    const parentMeta = branches.get(meta.parent);
    const parentInherited = parentMeta?.parent ? fullChain(meta.parent, visiting).slice(0, -parentOwn.length || undefined) : [];
    const inherited = parentMeta?.parent
      ? [...parentInherited, ...parentOwn.slice(0, Math.min(meta.forkCount, parentOwn.length))]
      : parentOwn.slice(0, Math.min(meta.forkCount, parentOwn.length));
    return [...inherited, ...own];
  }

  return { branches, transcripts, authorityBranch, fullChain };
}

function loadDshRecording(sessionFile: string, events: Event[]) {
  const { transcripts, fullChain } = reconstructDshBranches(sessionFile, events);
  const out: RecordingItem[] = [];
  let aborted = 0, skippedError = 0;
  for (const [branch, own] of transcripts) {
    const chainAll = fullChain(branch);
    const inheritedLen = chainAll.length - own.length;
    for (let i = 0; i < own.length; i++) {
      const line = own[i];
      const m = line.type === "message" ? line.message : null;
      if (m?.role !== "assistant") continue;
      const cancelled = m.stopReason === "aborted";
      if (!cancelled && (m.stopReason === "error" || m.errorMessage != null)) { skippedError++; continue; }
      const prefix = chainAll.slice(0, inheritedLen + i);
      const context = sessionContext(prefix);
      if (cancelled) aborted++;
      const entryId = line.id.includes(":") ? line.id.slice(line.id.indexOf(":") + 1) : line.id;
      out.push({
        key: requestKey(context),
        context_key: contextKey(context),
        ...(cancelled ? { stopReason: "aborted" } : { reply: replyParts(m) }),
        branch_id: branch,
        session_entry_id: entryId,
      });
    }
  }
  const inputs: string[] = [];
  const consumed = new Set<string>();
  for (const event of events) {
    if (event.message !== "transcript" || !event.branch_id) continue;
    const dedupKey = `${event.branch_id}:${event.session_entry_id}`;
    if (consumed.has(dedupKey)) continue;
    const normalized = normalizeDshTranscriptEntry(event.entry, dedupKey);
    if (normalized?.type !== "message" || normalized.message?.role !== "user") continue;
    consumed.add(dedupKey);
    const content = normalized.message.content;
    if (typeof content !== "string" && (!Array.isArray(content) || content.some(p => p.type !== "text"))) {
      throw Error(`User input ${dedupKey} requires unsupported non-text input`);
    }
    inputs.push(typeof content === "string" ? content : content.map(p => p.text).join("\n"));
  }
  return { recording: out, inputs, aborted, skippedError };
}

export function loadRecording(run: string) {
  const { sessionFile, driver, events } = resolveRunLedger(run);
  if (driver === "dsh") return loadDshRecording(sessionFile, events);

  const sessionRows: unknown[] = fs.readFileSync(sessionFile, "utf8")
    .split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line));
  for (const row of sessionRows) {
    if (!isObject(row) || typeof row.type !== "string" || typeof row.id !== "string") throw Error("Invalid native session entry");
    if (row.parentId != null && typeof row.parentId !== "string") throw Error(`Invalid native parent ${row.id}`);
    if (row.type === "message" && !isMessage(row.message)) throw Error(`Invalid native message ${row.id}`);
  }
  const session = sessionRows as Entry[];
  const entries = session.filter(e => e.type !== "session");
  const byId = new Map(entries.map(e => [e.id, structuredClone(e)]));
  if (byId.size !== entries.length || entries.some(e => !e.id)) throw Error("Missing or duplicate native session ID");
  const owner = new Map<string, string>();
  const transcripts = new Map<string, string[]>();
  const candidates = new Map<string, Event>();
  const chances = new Map<string, Observation>();
  const branchKinds = new Map<string, string>();
  const promoted = new Set<string>();
  // File order is authoritative. t_ms is relative to the current control plane process.
  for (const e of events) {
    if (e.observation?.event === "chance_created" && e.observation.chance_id) {
      chances.set(e.observation.chance_id, e.observation);
    }
    if (e.observation?.event === "branch_created" && e.observation.branch_id && e.observation.speculation_kind) {
      branchKinds.set(e.observation.branch_id, e.observation.speculation_kind);
    }
    if (e.message === "candidate_created") {
      if (candidates.has(e.branch_id)) throw Error(`Duplicate Candidate ${e.branch_id}`);
      candidates.set(e.branch_id, e);
    }
    if (e.operation === "promote" && e.status === "applied") promoted.add(e.branch_id);
    if (e.message !== "transcript") continue;
    const id = e.session_entry_id, branch = e.branch_id;
    if (!id || !branch || !byId.has(id)) throw Error(`Invalid transcript reference ${id}`);
    if (owner.has(id)) {
      if (owner.get(id) !== branch) throw Error(`Ambiguous transcript owner ${id}`);
      continue;
    }
    owner.set(id, branch);
    const list = transcripts.get(branch) ?? [];
    list.push(id);
    transcripts.set(branch, list);
  }
  function chain(id: string | null | undefined) {
    const result: Entry[] = [], seen = new Set<string>();
    while (id) {
      if (seen.has(id)) throw Error(`Cyclic native history at ${id}`);
      seen.add(id);
      const e = byId.get(id);
      if (!e) throw Error(`Missing native parent ${id}`);
      result.unshift(e);
      id = e.parentId;
    }
    return result;
  }
  // Only the first post-batch edge of tool-injection candidates needs repair, and it need not be a reply.
  for (const [branch, c] of candidates) {
    const ids = transcripts.get(branch) ?? [];
    if (!ids.length) continue;
    const chance = chances.get(c.chance_id);
    if (!chance || chance.parent_branch_id !== c.parent) throw Error(`Missing Chance relation for ${branch}`);
    const first = byId.get(ids[0]);
    if (!first) throw Error(`Missing first transcript entry for ${branch}`);
    const modelSpeculation = branchKinds.get(branch) === "model_inference" || chance.tool_name === "model_inference";
    if (modelSpeculation) {
      chain(first.id);
      continue;
    }
    if (first.type !== "message" || first.message?.role !== "toolResult") throw Error(`Missing injected input for ${branch}`);
    const checkpoint = byId.get(first.parentId ?? ""), content = checkpoint?.message?.content;
    const calls = Array.isArray(content) ? content.filter(p => p.type === "toolCall") : undefined;
    if (checkpoint?.message?.role !== "assistant" || owner.get(checkpoint.id) !== c.parent || !calls?.some(p => p.id === chance.operation_id)) {
      throw Error(`Invalid native checkpoint for ${branch}`);
    }
    if (ids.length < calls.length) throw Error(`Incomplete injected batch for ${branch}`);
    let tail = checkpoint.id;
    for (let i = 0; i < calls.length; i++) {
      const input = byId.get(ids[i]);
      if (!input || input.parentId !== tail || input.type !== "message" || input.message?.role !== "toolResult" || input.message.toolCallId !== calls[i].id) {
        throw Error(`Invalid injected batch for ${branch}`);
      }
      tail = input.id;
    }
    if (ids.length === calls.length) continue;
    const continuation = chain(ids[calls.length]);
    if (continuation.some(e => e.id === tail)) continue;
    if (!promoted.has(branch)) throw Error(`Unexplained detached continuation for ${branch}`);
    const ancestors = new Set(chain(checkpoint.id).map(e => e.id));
    let index = continuation.length - 1;
    while (index >= 0 && !ancestors.has(continuation[index].id) && owner.get(continuation[index].id) !== c.parent) {
      const e = continuation[index], branchOwner = owner.get(e.id);
      if (branchOwner && branchOwner !== branch) throw Error(`Ambiguous continuation ${e.id} for ${branch}`);
      if (e.type === "custom_message" && e.customType === "notification" && !events.some(x => x.operation === "promote" && x.branch_id === branch && x.command_id === e.details?.command_id && x.status === "applied")) {
        throw Error(`Unlinked notification ${e.id}`);
      }
      index--;
    }
    const source = continuation[index], moved = continuation[index + 1];
    if (!moved || source?.message?.role !== "toolResult" || owner.get(source.id) !== c.parent) {
      throw Error(`Cannot identify Promote edge for ${branch}`);
    }
    const sourcePath = chain(source.id), start = sourcePath.findIndex(e => e.id === checkpoint.id);
    const results = sourcePath.slice(start + 1).filter(e => e.type === "message");
    const operations = new Set(results.map(e => e.message?.toolCallId));
    if (start < 0 || results.length !== calls.length || operations.size !== calls.length || results.some(e => e.message?.role !== "toolResult") || calls.some(call => !operations.has(call.id))) {
      throw Error(`Ambiguous Promote source batch for ${branch}`);
    }
    moved.parentId = tail;
  }
  const out: RecordingItem[] = [];
  let aborted = 0, skippedError = 0;
  for (const line of entries) {
    const m = line.type === "message" ? line.message : null;
    if (m?.role !== "assistant") continue;
    const cancelled = m.stopReason === "aborted";
    if (!cancelled && (m.stopReason === "error" || m.errorMessage != null)) { skippedError++; continue; }
    const branch = owner.get(line.id);
    if (!branch) throw Error(`Missing transcript branch for assistant ${line.id}`);
    const context = sessionContext(chain(byId.get(line.id)?.parentId));
    if (cancelled) aborted++;
    out.push({
      key: requestKey(context),
      context_key: contextKey(context),
      ...(cancelled ? { stopReason: "aborted" } : { reply: replyParts(m) }),
      branch_id: branch,
      session_entry_id: line.id,
    });
  }
  const inputs: string[] = [];
  const consumed = new Set<string>();
  for (const event of events) {
    if (event.message !== "transcript" || consumed.has(event.session_entry_id)) continue;
    const entry = byId.get(event.session_entry_id);
    if (entry?.type !== "message" || entry.message?.role !== "user") continue;
    consumed.add(entry.id);
    const content = entry.message.content;
    if (typeof content !== "string" && (!Array.isArray(content) || content.some(p => p.type !== "text"))) {
      throw Error(`User input ${entry.id} requires unsupported non-text input`);
    }
    inputs.push(typeof content === "string" ? content : content.map(p => p.text).join("\n"));
  }
  return { recording: out, inputs, aborted, skippedError };
}
