#!/usr/bin/env node
import crypto from "node:crypto";
import type { ContentPart, Entry, Message, ReplyPart } from './types.ts';

function textOfContent(content: Message['content']) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  const text = content.filter((b) => b && b.type === "text").map((b) => b.text ?? "").join("\n");
  if (text) return text;
  if (content.some((b) => b && (b.type === "image" || b.type === "input_image"))) return "(see attached image)";
  return "(no tool output)";
}

export function stable(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(stable).join(",")}]`;
  if (value && typeof value === "object") return `{${Object.keys(value).sort().map(k => `${JSON.stringify(k)}:${stable((value as Record<string, unknown>)[k])}`).join(",")}}`;
  return JSON.stringify(value) ?? 'undefined';
}

function argsOf(call: ContentPart) {
  const a = call?.function?.arguments ?? call?.arguments ?? {};
  if (typeof a !== "string") return a || {};
  try { return JSON.parse(a); } catch { return a; }
}
function callsOf(message: Message) {
  if (Array.isArray(message?.tool_calls)) return message.tool_calls;
  return Array.isArray(message?.content) ? message.content.filter(p => p.type === 'toolCall') : [];
}

function normalizeToolBatch(tools: Message[], prior: ContentPart[]) {
  const byId = new Map<string | undefined, { call: ContentPart; order: number }>();
  prior.forEach((c, order) => byId.set(c.id ?? c.toolCallId, { call: c, order }));
  return tools.map(t => {
    const id = t.tool_call_id ?? t.toolCallId;
    const matched = byId.get(id);
    const call = matched?.call || { type: 'toolCall' };
    const item = { name: call.function?.name ?? call.name ?? t.toolName ?? "", arguments: argsOf(call), result: textOfContent(t.content) };
    return { order: matched ? matched.order : Number.MAX_SAFE_INTEGER, key: stable(item), item };
  }).sort((a, b) => a.order - b.order || (a.key < b.key ? -1 : a.key > b.key ? 1 : 0)).map(x => x.item);
}

export function requestKey(messages: Message[]) {
  const ms = (Array.isArray(messages) ? messages : []).map(m => m?.role === "custom" ? {...m, role:"user"} : m);
  let ai = -1;
  for (let i = ms.length - 1; i >= 0; i--) if (ms[i]?.role === "assistant") { ai = i; break; }
  const tail = ai >= 0 ? ms.slice(ai + 1) : [];
  const tools = tail.filter(m => m?.role === "tool" || m?.role === "toolResult");
  let material: unknown;
  if (tools.length) {
    material = normalizeToolBatch(tools, ai >= 0 ? callsOf(ms[ai]) : []);
  } else {
    const user = [...ms].reverse().find(m => m?.role === "user");
    material = textOfContent(user?.content ?? "");
  }
  // Pi sends custom messages as user context, so include them in the request key.
  const users = tail.filter(m => m?.role === "user");
  if (tools.length && users.length) material = { material, users: users.map(m => textOfContent(m.content)) };
  return crypto.createHash("sha256").update(stable(material)).digest("hex");
}

export type CanonicalTurn =
  | { role: "user"; text: string }
  | { role: "assistant"; text: string; calls: { name: string; arguments: unknown }[] }
  | { role: "toolBatch"; results: { name: string; arguments: unknown; result: string }[] };

export function canonicalMessages(messages: Message[]): CanonicalTurn[] {
  const ms = (Array.isArray(messages) ? messages : [])
    .filter(m => m && m.role !== "system")
    .map(m => m.role === "custom" ? { ...m, role: "user" } : m);
  const turns: CanonicalTurn[] = [];
  let lastAssistant: Message | undefined;
  let pendingTools: Message[] = [];
  const flushTools = () => {
    if (!pendingTools.length) return;
    turns.push({ role: "toolBatch", results: normalizeToolBatch(pendingTools, lastAssistant ? callsOf(lastAssistant) : []) });
    pendingTools = [];
  };
  for (const m of ms) {
    if (m.role === "tool" || m.role === "toolResult") {
      pendingTools.push(m);
      continue;
    }
    flushTools();
    if (m.role === "assistant") {
      lastAssistant = m;
      const parts = replyParts(m);
      const texts: string[] = [];
      const calls: { name: string; arguments: unknown }[] = [];
      for (const p of parts) {
        if (p.type === "text") { if (p.text && p.text.trim().length > 0) texts.push(p.text); }
        else calls.push({ name: p.name ?? "", arguments: p.arguments ?? {} });
      }
      const text = texts.join("");
      if (text || calls.length) turns.push({ role: "assistant", text, calls });
    } else if (m.role === "user") {
      turns.push({ role: "user", text: textOfContent(m.content) });
    }
  }
  flushTools();
  return turns;
}

export function contextKey(messages: Message[]) {
  return crypto.createHash("sha256").update(stable(canonicalMessages(messages))).digest("hex");
}

export function replyParts(message: Message): ReplyPart[] {
  const parts: ContentPart[] = [
    ...(Array.isArray(message?.content) ? message.content : (typeof message?.content === "string" ? [{type:"text", text:message.content}] : [])),
    ...(message?.tool_calls ?? []).map(c => ({type:"toolCall", id:c.id, name:c.function?.name, arguments:argsOf(c)})),
  ];
  return parts.filter(p => p?.type === "text" || p?.type === "toolCall").map(p => p.type === "toolCall" ? { type: "toolCall", id: p.id, name: p.name, arguments: p.arguments ?? {} } : { type: "text", text: p.text ?? "" });
}

export function messageBody(entry: Entry) {
  if (entry.type === "custom_message") return { role: "custom", customType: entry.customType, content: entry.content ?? [], display: entry.display, details: entry.details, timestamp: Date.parse(entry.timestamp ?? '') };
  return entry.type === "message" ? entry.message : {};
}

export function sessionContext(path: Entry[], { includeNotifications = true }: { includeNotifications?: boolean } = {}) {
  const compaction = path.findLastIndex(e => e.type === "compaction");
  let selected = path;
  if (compaction >= 0) {
    const c = path[compaction], kept = path.findIndex(e => e.id === c.firstKeptEntryId);
    if (c.firstKeptEntryId && (kept < 0 || kept > compaction)) throw Error(`Missing compaction retained entry ${c.firstKeptEntryId}`);
    selected = [c, ...(kept >= 0 ? path.slice(kept, compaction).filter(e => e.message?.role !== "system") : []), ...path.slice(compaction + 1)];
  }
  const edits = new Map(selected.filter(e => e.type === "context_edit").map(e => [e.targetId, e]));
  const messages: Message[] = [];
  for (const [i, e] of selected.entries()) {
    const edit = edits.get(e.id);
    if (edit?.replacement === null) continue;
    let projected: Message[] = [];
    if (e.type === "message") {
      if (!e.message) throw Error(`Missing message ${e.id}`);
      projected = [e.message];
    }
    if (e.type === "custom_message" && (includeNotifications || e.customType !== "notification")) projected = [{ role: "user", content: e.content ?? [] }];
    if (e.type === "branch_summary" && e.summary) projected = [{ role: "user", content: `The following is a summary of a branch that this conversation came back from:\n\n<summary>\n${e.summary}</summary>` }];
    if (e.type === "compaction" && i === 0) projected = [...(e.systemMessage ? [e.systemMessage] : []), { role: "user", content: `The conversation history before this point was compacted into the following summary:\n\n<summary>\n${e.summary}\n</summary>` }];
    for (let m of projected) {
      if (!m.role || !["system", "user", "assistant", "toolResult"].includes(m.role)) throw Error(`Unsupported persisted message role ${m.role}`);
      if (edit?.replacement && ["message", "custom_message"].includes(e.type) && ["user", "assistant", "toolResult"].includes(m.role)) m = { ...m, content: edit.replacement.content };
      if (m.role === "assistant" && ["aborted", "error"].includes(m.stopReason ?? '')) continue;
      if (m.role === "toolResult") {
        const previous = messages.findLastIndex(x => x.role === "toolResult" && x.toolCallId === m.toolCallId);
        const assistant = messages.findLastIndex(x => x.role === "assistant");
        if (previous > assistant) messages.splice(previous, 1);
      }
      messages.push(m);
    }
  }
  return messages;
}
