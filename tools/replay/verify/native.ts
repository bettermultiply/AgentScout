#!/usr/bin/env node
import assert from "node:assert/strict";
import fs from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import { spawnSync } from "node:child_process";
import { compareRuns } from "../compare.ts";
import { requestKey } from "../normalize.ts";
import { loadRecording } from "../recording.ts";
import type { Message } from '../types.ts';

const root = fs.mkdtempSync(join(tmpdir(), 'replay-native-'));
process.once('exit', () => fs.rmSync(root, {recursive: true, force: true}));
const runDir = join(root, "run");
const nativeSession = join(root, "native-session.jsonl");
fs.mkdirSync(runDir);
const entry = (type: string, id: string, parentId: string | null, more: object) => ({ type, id, parentId, timestamp: "2026-11-13T00:00:00Z", ...more });
const message = (id: string, parentId: string | null, message: Message) => entry("message", id, parentId, { message });
const call = (id: string, name: string) => ({ type: "toolCall", id, name, arguments: { x: 1 } });
const assistant = (content: Message['content']) => ({ role: "assistant", content, stopReason: "stop" });
const result = (toolCallId: string, text: string) => ({ role: "toolResult", toolCallId, content: [{ type: "text", text }] });
const calls = assistant([call("op-a", "alpha"), call("op-b", "beta")]);
const next = assistant([call("op-c", "gamma")]);
const session = [
  { type: "session", version: 3, id: "header" },
  message("u", null, { role: "user", content: "start" }),
  message("a", "u", calls),
  message("r-b", "a", result("op-b", "actual-b")),
  message("r-a", "r-b", result("op-a", "actual-a")),
  message("p-a", "a", result("op-a", "predicted-a")),
  message("p-b", "p-a", result("op-b", "sibling-b")),
  // Promote rewired this plain custom entry, not the assistant.
  entry("custom", "state", "r-a", { customType: "local-state", data: {} }),
  entry("compaction", "compact", "state", { summary: "kept summary", firstKeptEntryId: "a", tokensBefore: 12 }),
  entry("context_edit", "edit", "compact", { targetId: "p-a", replacement: { content: "edited-prediction" } }),
  entry("custom_message", "note", "edit", { customType: "notification", content: "accepted", display: false, details: { command_id: "cmd-1" } }),
  message("next", "note", next),
  message("real-c", "next", result("op-c", "actual-c")),
  message("pred-c", "next", result("op-c", "predicted-c")),
  message("done", "real-c", assistant([{ type: "text", text: "done" }])),
  entry("custom", "tip", "done", { customType: "authority", data: { branch_id: "nested", parentId: "done" } }),
];
const transcript = (session_entry_id: string, branch_id: string, t_ms: number) => ({ message: "transcript", session_entry_id, branch_id, t_ms });
const chance = (chance_id: string, parent_branch_id: string, operation_id: string) => ({ observation: { event: "chance_created", chance_id, parent_branch_id, operation_id } });
const candidate = (branch_id: string, parent: string, chance_id: string) => ({ message: "candidate_created", branch_id, parent, chance_id });
const promote = (branch_id: string, command_id: string) => ({ operation: "promote", branch_id, command_id, status: "applied" });
const events: object[] = [
  { message: "agent_ready", session: { driver: "pi", file: nativeSession } },
  transcript("u", "root", 1), transcript("a", "root", 2),
  chance("chance-a", "root", "op-a"), candidate("child", "root", "chance-a"),
  transcript("r-b", "root", 3), transcript("r-a", "root", 4),
  transcript("p-a", "child", 0), transcript("p-b", "child", 0),
  transcript("note", "child", 1), transcript("next", "child", 2), promote("child", "cmd-1"),
  chance("chance-b", "child", "op-c"), candidate("nested", "child", "chance-b"),
  transcript("real-c", "child", 3), transcript("pred-c", "nested", 0),
  transcript("done", "nested", 1), promote("nested", "cmd-2"),
];
const write = () => {
  fs.writeFileSync(nativeSession, session.map(e => JSON.stringify(e)).join("\n") + "\n");
  fs.writeFileSync(join(runDir, "events.jsonl"), events.map(e => JSON.stringify(e)).join("\n") + "\n");
};
write();
assert.equal(fs.existsSync(join(runDir, "session.jsonl")), false);
const before = [nativeSession, join(runDir, "events.jsonl")].map(f => fs.readFileSync(f, "utf8"));
let exported = spawnSync(process.execPath, ["tools/replay/export.ts", runDir], { encoding: "utf8" });
assert.equal(exported.status, 0, exported.stderr);
const out = JSON.parse(fs.readFileSync(join(runDir, "recording.json"), 'utf8'));
assert.equal(out.length, 3);
assert.equal(out[1].key, requestKey([calls, result("op-a", "edited-prediction"), result("op-b", "sibling-b"), { role: "user", content: "accepted" }]));
assert.equal(out[2].key, requestKey([next, result("op-c", "predicted-c")]));
assert.deepEqual([nativeSession, join(runDir, "events.jsonl")].map(f => fs.readFileSync(f, "utf8")), before, "source files mutated");
events.push(transcript("next", "other", 0)); write();
exported = spawnSync(process.execPath, ["tools/replay/export.ts", runDir], { encoding: "utf8" });
assert.notEqual(exported.status, 0); assert.match(exported.stderr, /Ambiguous transcript owner/);

// Verify model_inference speculation candidates (no injected toolResult batch) and dsh driver runs.
const modelRun = join(root, "model-run");
const modelSession = join(root, "model-session.jsonl");
fs.mkdirSync(modelRun);
fs.writeFileSync(modelSession, [
  { type: "session", version: 3, id: "m-header" },
  message("mu", null, { role: "user", content: "inspect codebase" }),
  message("ma-cand", "mu", assistant([{ type: "text", text: "draft reply" }])),
  entry("custom", "m-tip", "ma-cand", { customType: "authority", data: { branch_id: "cand-m", parentId: "ma-cand" } }),
].map(e => JSON.stringify(e)).join("\n") + "\n");
fs.writeFileSync(join(modelRun, "events.jsonl"), [
  { message: "agent_released", session: { driver: "pi", file: modelSession } },
  transcript("mu", "authority", 1),
  { observation: { event: "chance_created", chance_id: "ch-m", parent_branch_id: "authority", operation_id: "inf-1", tool_name: "model_inference" } },
  { observation: { event: "branch_created", branch_id: "cand-m", parent_branch_id: "authority", role: "candidate", chance_id: "ch-m", speculation_kind: "model_inference" } },
  candidate("cand-m", "authority", "ch-m"),
  transcript("ma-cand", "cand-m", 2),
  promote("cand-m", "cmd-m"),
].map(e => JSON.stringify(e)).join("\n") + "\n");
const modelLoaded = loadRecording(modelRun);
assert.equal(modelLoaded.recording.length, 1);
assert.deepEqual(modelLoaded.inputs, ["inspect codebase"]);

const dshRun = join(root, "dsh-run");
const dshSession = join(root, "dsh-session.jsonl");
fs.mkdirSync(dshRun);
fs.writeFileSync(dshSession, "{}\n");
fs.writeFileSync(join(dshRun, "events.jsonl"), [
  { message: "run_metadata", driver: "dsh" },
  { message: "agent_released", session: { driver: "dsh", file: dshSession } },
  { observation: { event: "branch_created", branch_id: "authority", role: "authority" } },
  { message: "transcript", branch_id: "authority", session_entry_id: "0", entry: { role: "user", content: [{ type: "text", text: "inspect codebase" }], source: { kind: "user" } } },
  { observation: { event: "branch_created", branch_id: "cand-dsh", parent_branch_id: "authority", role: "candidate", speculation_kind: "model_inference" } },
  { message: "transcript", branch_id: "cand-dsh", session_entry_id: "1", entry: { role: "user", content: [{ type: "text", text: "guidance" }], source: { kind: "plugin:ascout-notification" } } },
  { message: "transcript", branch_id: "cand-dsh", session_entry_id: "2", entry: { role: "assistant", content: [{ type: "text", text: "draft reply" }] } },
  { observation: { event: "authority_changed", branch_id: "cand-dsh", previous_authority: "authority" } },
].map(e => JSON.stringify(e)).join("\n") + "\n");
const dshLoaded = loadRecording(dshRun);
assert.equal(dshLoaded.recording.length, 1);
assert.deepEqual(dshLoaded.inputs, ["inspect codebase"]);
const cmp = compareRuns(modelRun, dshRun);
assert.equal(cmp.equivalent, true, JSON.stringify(cmp));

console.log(`native export PASS: decoupled session.file, parallel reverse completion, nested Promote, model_inference speculation, dsh driver equivalence`);
