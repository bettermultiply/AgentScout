// @ts-nocheck
import type { ToolCall, ToolResultMessage } from '../../../pi/packages/ai/src/types.ts';
import { createRequire } from 'node:module';
import { resolve, join } from 'node:path';
import { recordPolicyModelUsage } from '../core/telemetry.ts';
import { loadModelRuntime } from './model-runtime.ts';
import {
    createHost,
    createToolEvidenceTracker,
    formatToolActionResult,
    mergeReusedContent,
    reusedToolText,
    pendingSiblingCalls,
    runTurnContinuation,
    READ_OPERATIONS,
    WRITE_OPERATIONS,
    type ProductDriver,
} from '../core/index.ts';
import { SessionTree } from './session-tree.ts';
import { Notifications } from './notification.ts';
import { realpathSync, statSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
import {environmentTools} from './tools.ts';
import {withWorkspaceFingerprint, workspaceFingerprintCommand, workspaceFingerprintOutput} from './workspace-fingerprint.ts';
import { Interaction } from './interaction.ts';
import { RetainedToolResults } from './retained-tool-results.ts';
import { packReuseSources, reuseSourceIds, type ToolReuse } from './tool-reuse.ts';

const root = process.env.ASCOUT_PI_ROOT;
if (!root) throw Error('ASCOUT_PI_ROOT is required');
const require = createRequire(resolve(root, 'package.json'));
const { createAgentSession: createNativeAgentSession, DefaultResourceLoader, SettingsManager, getAgentDir, SessionManager, ModelRuntime, resolveCliModel, convertToLlm } = require(resolve(root, 'packages/coding-agent/src/index.ts'));
let markRuntimeStreamFunction;
try { ({ markRuntimeStreamFunction } = require(resolve(root, 'packages/coding-agent/src/core/agent-session.ts'))); } catch {}
async function continueSession(session) {
    if (typeof session.continue === 'function') return session.continue();
    if (session._isAgentRunActive) throw new Error('Agent session is already processing');
    session._isAgentRunActive = true;
    session._agentRunAbortRequested = false;
    session._failedResponse = undefined;
    try {
        await session.agent.continue();
        while (!session._agentRunAbortRequested && await session._handlePostAgentRun()) {
            if (session._agentRunAbortRequested) break;
            await session.agent.continue();
        }
    } finally {
        session._failedResponse = undefined;
        session._flushPendingBashMessages();
        session._flushPendingCustomMessages();
        await session._emitAgentSettled();
    }
}
function syntheticModelStream(message) {
    const events = [{type: 'start', partial: message}];
    message.content.forEach((part, contentIndex) => {
        if (part.type === 'text') {
            events.push(
                {type: 'text_start', contentIndex, partial: message},
                {type: 'text_delta', contentIndex, delta: part.text, partial: message},
                {type: 'text_end', contentIndex, content: part.text, partial: message},
            );
        } else if (part.type === 'toolCall') {
            events.push(
                {type: 'toolcall_start', contentIndex, partial: message},
                {type: 'toolcall_end', contentIndex, toolCall: part, partial: message},
            );
        }
    });
    events.push({type: 'done', reason: message.stopReason, message});
    return {
        async result() { return message; },
        async *[Symbol.asyncIterator]() { for (const event of events) yield event; },
    };
}
const { BUILTIN_SLASH_COMMANDS } = require(resolve(root, 'packages/coding-agent/src/core/slash-commands.ts'));
const { defaultModelPerProvider } = require(resolve(root, 'packages/coding-agent/src/core/model-resolver.ts'));
const builtInCommands = BUILTIN_SLASH_COMMANDS
    .filter(({name}) => ['model', 'login', 'logout', 'compact', 'thinking'].includes(name))
    .map(command => ({...command, source:'builtin'}));
const builtInNames = new Set(builtInCommands.map(({name}) => name));
const nativeCommandSources = new WeakMap();
// Capture is opt-in: frozen contexts can contain sensitive user and tool data.
const captureModelRequests = process.env.ASCOUT_CAPTURE_MODEL_REQUESTS === '1';
const requestOrigins = new WeakMap();
const deliveryOrigin = message => requestOrigins.get(message) ??
    (message.role === 'custom' && message.customType === 'notification' ? message.details?.ascoutDelivery : undefined);
let nextModelRequest = 1;

async function createAgentSession({beforeModelInference, ...options}) {
    const agentDir = options.agentDir ?? getAgentDir();
    const settingsManager = options.settingsManager ?? SettingsManager.create(options.cwd, agentDir);
    let extension;
    const resourceLoader = new DefaultResourceLoader({
        cwd: options.cwd, agentDir, settingsManager,
        extensionFactories: [api => { extension = api; }],
    });
    await resourceLoader.reload();
    const result = await createNativeAgentSession({...options, agentDir, settingsManager, resourceLoader,
        modelRuntime: modelForkRuntime(options.modelRuntime)});
    if (beforeModelInference) {
        if (captureModelRequests) {
            const agent = result.session.agent;
            const convert = agent.convertToLlm.bind(agent);
            agent.convertToLlm = async messages => {
                const converted = [];
                let start = 0;
                for (let i = 0; i < messages.length; i++) {
                    const message = messages[i];
                    const origin = deliveryOrigin(message);
                    if (!origin) continue;
                    if (start < i) converted.push(...await convert(messages.slice(start, i)));
                    for (const value of await convert([message])) {
                        requestOrigins.set(value, origin);
                        converted.push(value);
                    }
                    start = i + 1;
                }
                if (start < messages.length) converted.push(...await convert(messages.slice(start)));
                return converted;
            };
        }
        const baseStream = result.session.agent.streamFunction.bind(result.session.agent);
        const wrappedStream = async (model, context, streamOptions) => {
            const finishModelInference = await beforeModelInference(model, context, streamOptions?.signal);
            try {
                const stream = finishModelInference?.syntheticMessage
                    ? syntheticModelStream(finishModelInference.syntheticMessage)
                    : await baseStream(model, context, streamOptions);
                if (finishModelInference) {
                    const streamResult = stream.result.bind(stream);
                    const iterate = stream[Symbol.asyncIterator].bind(stream);
                    const finished = streamResult().then(
                        message => finishModelInference(
                            streamOptions?.signal?.aborted || message.stopReason === 'aborted'
                                ? 'cancelled'
                                : message.stopReason === 'error'
                                    ? 'failed'
                                    : 'succeeded',
                        ),
                        () => finishModelInference(streamOptions?.signal?.aborted ? 'cancelled' : 'failed'),
                    );
                    stream.result = async () => {
                        const message = await streamResult();
                        await finished;
                        return message;
                    };
                    stream[Symbol.asyncIterator] = async function* () {
                        for await (const event of { [Symbol.asyncIterator]: iterate }) {
                            finishModelInference.onStreamEvent?.(event);
                            if (event.type === 'done' || event.type === 'error') await finished;
                            yield event;
                        }
                        await finished;
                    };
                    void finished.catch(() => undefined);
                }
                return stream;
            } catch (error) {
                if (finishModelInference) await finishModelInference(streamOptions?.signal?.aborted ? 'cancelled' : 'failed');
                throw error;
            }
        };
        result.session.agent.streamFunction = wrappedStream;
        if (result.session.modelRuntime) markRuntimeStreamFunction?.(wrappedStream, result.session.modelRuntime);
    }
    nativeCommandSources.set(result.session, () => {
        const commands = new Map(builtInCommands.map(command => [command.name, command]));
        for (const command of extension.getCommands()) {
            if (!commands.has(command.name)) commands.set(command.name, command);
        }
        return [...commands.values()];
    });
    return result;
}
const nativeReference = JSON.parse(process.env.ASCOUT_OPEN_SESSION ?? 'null');
function openNativeSession(reference) {
    const file = realpathSync(reference.file);
    const info = statSync(file);
    if (!info.isFile() || info.size === 0) throw Error(`Invalid Pi session reference: ${file}`);
    const manager = SessionManager.open(file);
    const header = manager.getHeader();
    if (!header?.id || (reference.id && reference.id !== header.id) ||
        (reference.cwd && reference.cwd !== header.cwd)) {
        throw Error(`Pi session identity mismatch: ${file}`);
    }
    return manager;
}
let tree = new SessionTree(nativeReference ? openNativeSession(nativeReference) : SessionManager.create(process.cwd()));
const promptCacheSessionId = tree.manager.getSessionId?.() ?? tree.manager.getHeader().id;
const nativeTail = nativeReference ? tree.tail(tree.authority) : undefined;
tree.readOnlyUntilPrompt = Boolean(nativeReference);

const { Type } = require('typebox');
const args = process.argv.slice(2);
const socketPath = args.shift();
const agentId = args.shift() ?? 'agent';
const taskId = process.env.ASCOUT_TASK_ID ?? '';
const executionResults = createToolEvidenceTracker();
const simulatedTools = new Map();
const realToolExecutors = new WeakMap();
const activeToolBranches = new Map<string, Array<{branch: string; signal: AbortSignal | undefined}>>();
function registerToolBranch(operation: string, branch: string, signal: AbortSignal | undefined) {
    const entries = activeToolBranches.get(operation) ?? [];
    entries.push({branch, signal});
    activeToolBranches.set(operation, entries);
}
function claimToolBranch(operation: string, signal: AbortSignal | undefined): string | undefined {
    const entries = activeToolBranches.get(operation);
    if (!entries?.length) return undefined;
    const index = signal === undefined ? 0 : entries.findIndex(entry => entry.signal === signal);
    const [entry] = entries.splice(index >= 0 ? index : 0, 1);
    if (!entries.length) activeToolBranches.delete(operation);
    return entry?.branch;
}
function unregisterToolBranch(operation: string, branch: string, signal: AbortSignal | undefined) {
    const entries = activeToolBranches.get(operation);
    if (!entries) return;
    const index = entries.findIndex(entry => entry.branch === branch && entry.signal === signal);
    if (index >= 0) entries.splice(index, 1);
    if (!entries.length) activeToolBranches.delete(operation);
}
function clearToolBranches(branch: string) {
    for (const [operation, entries] of activeToolBranches) {
        const remaining = entries.filter(entry => entry.branch !== branch);
        if (remaining.length) activeToolBranches.set(operation, remaining);
        else activeToolBranches.delete(operation);
    }
}
const reusedToolResults = new Map<string, {source?: ToolResultMessage; packed?: string; remainder?: ToolReuse; origin: object}>();
const retainedToolResults = new RetainedToolResults();
let nextAction = 1;
if (!socketPath) throw Error('usage: main.ts <socket> <agent> [--model provider/model] [--thinking level]');
let modelPattern, modelsPath;
let thinkingLevel = (nativeReference && tree.manager.buildSessionContext().thinkingLevel) || 'low';
while (args.length) {
    const flag = args.shift(), value = args.shift();
    if (!value) throw Error(`${flag} requires a value`);
    if (flag === '--model') modelPattern = value;
    else if (flag === '--models') modelsPath = value;
    else if (flag === '--thinking') thinkingLevel = value;
    else throw Error(`Unknown argument ${flag}`);
}
if (!thinkingLevel?.trim()) throw Error('Invalid thinking level');
// Keep credentials and the model registry separate from the writable Pi session state.
const authDir = process.env.ASCOUT_PI_AUTH_DIR || getAgentDir();
const { runtime: modelRuntime } = await loadModelRuntime(
    () => ModelRuntime.create({ authPath: join(authDir, 'auth.json'), modelsPath: join(authDir, 'models.json') }),
    modelsPath,
);
let model;
if (modelPattern) {
    const resolved = resolveCliModel({ cliModel:modelPattern, cliThinking:thinkingLevel, modelRuntime });
    if (resolved.error || !resolved.model) throw Error(resolved.error ?? 'Unknown model');
    model = resolved.model;
}
tree.initialize(model,thinkingLevel);
const sessions = new Map(), checkpoints = new Map();
const cancelled = new Set();
const aborting = new Set();
const modelActions = new Map();
const modelForks = new Map();
const yieldCandidates = new Map();
const transcriptQueues = new Map();
const transcriptScans = new Map();
const reportedEntries = new Set();
const continuations = new Map<string, AbortController>();
const branchTasks = new Map();
const parkedModels=new Set();
const acceptanceInputs = new Map();
const partialDeliveries = new Map();
const restartingCandidates = new Set<string>();
async function executionBoundary(branch, signal, scope) {
    await gate.waitUntilClear(branch, signal, scope, ['effect_gate']);
    if (cancelled.has(branch) || host.closing) throw Error('Branch execution interrupted');
}
const notifications = new Notifications();
const interaction = new Interaction(payload => report(payload));
const extensionBindings = new Map<string, Promise<void>>();
let commandCatalog;
let commandCatalogStarted = false;
function cacheCommands(session, branch) {
    if (branch !== authority || commandCatalogStarted) return;
    commandCatalogStarted = true;
    void extensionBindings.get(branch).then(async () => {
        commandCatalog = await nativeCommandSources.get(session)();
        await report({message:'commands_listed',branch_id:authority,request_id:'startup',commands:commandCatalog});
    }).catch(error => report({message:'branch_failed',branch_id:branch,reason:String(error)}));
}
function replacePredictedResults(branch, messages) {
    if (!tree.inputs.size || !tree.accepted?.size || !messages) return;
    const manager = tree.branches.get(branch)?.manager;
    const authorityManager = tree.branches.get(tree.authority)?.manager;
    const path = new Map(manager?.getBranch().map(entry => [entry.id, entry]));
    const authorityPath = manager === authorityManager ? path : new Set(authorityManager?.getBranch().map(entry => entry.id));
    for (const id of tree.accepted) {
        const input = tree.inputs.get(id);
        if (!input?.prediction || !path.has(input.pairedTail) || !authorityPath.has(input.pairedTail)) continue;
        const native = tree.resultPath(input);
        const results = new Map();
        let paired = path.get(input.pairedTail);
        for (const operation of [...input.operations].reverse()) {
            const actual = native.findLast(entry => entry.type === 'message'
                && entry.message.role === 'toolResult' && entry.message.toolCallId === operation)?.message
                ?? checkpoints.get(key(input.parent, operation))?.result;
            if (actual && paired?.message?.toolCallId === operation) {
                results.set(operation, {prediction: paired.message, actual});
            }
            paired = path.get(paired?.parentId);
        }
        for (const [index, message] of messages.entries()) {
            if (message.role !== 'toolResult') continue;
            const result = results.get(message.toolCallId);
            if (result && message.timestamp === result.prediction.timestamp) messages[index] = result.actual;
        }
    }
}
function bindInteraction(session,branch) {
    replacePredictedResults(branch, session.messages);
    interaction.resume(branch);
    sessions.set(branch,session);
    transcriptScans.set(branch, {entryIndex: tree.branches.get(branch).manager.getEntryCount(), entries: []});
    install(session,branch);
    // session_start can await a UI answer delivered through the command queue.
    const binding=session.bindExtensions({uiContext:interaction.context(branch)});
    extensionBindings.set(branch,binding);
    cacheCommands(session, branch);
    void binding.catch(error=>report({message:'branch_failed',branch_id:branch,reason:String(error)}));
}
async function stopSession(branch) {
    interaction.cancel(branch);
    await extensionBindings.get(branch)?.catch(()=>{});
    extensionBindings.delete(branch);
    const session=sessions.get(branch);
    const stopped = session?.abort();
    actions.cancel(branch);
    gate.clear(branch);
    await stopped;
    await Promise.allSettled([...(branchTasks.get(branch)??[])]);
    // Pi's dispose() does not emit session_shutdown. Emit it while appends are valid.
    if(session?.extensionRunner?.hasHandlers('session_shutdown'))
        await session.extensionRunner.emit({type:'session_shutdown',reason:'quit'});
    await session?.waitForIdle?.();
    try {
        appendPartialResults(branch);
        if (session) notifications.drain(session);
        syncTranscript(branch);
    } catch (error) {
        await report({message:'adapter_capability_gap',branch_id:branch,capability:'notification',status:'failed',reason:String(error)})
            .catch(() => {});
    }
    session?.dispose();sessions.delete(branch);modelActions.delete(branch);
    transcriptScans.delete(branch);
    transcriptQueues.delete(branch);
    modelForks.delete(branch);
    acceptanceInputs.delete(branch);
    partialDeliveries.delete(branch);
    tree.stop(branch);
    executionResults.clearBranch(branch);
    clearToolBranches(branch);
    for (const records of [checkpoints, reusedToolResults, simulatedTools]) {
        for (const id of records.keys()) if (JSON.parse(id)[0] === branch) records.delete(id);
    }
}
function publishToolResult(resultKey: string, result: ToolResultMessage) {
    const checkpoint = checkpoints.get(resultKey);
    if (checkpoint) checkpoint.result = result;
    retainedToolResults.set(resultKey, result);
    return checkpoint;
}
function abortContinuation(branch?: string) {
    for (const [id, controller] of continuations) {
        if (branch === undefined || id === branch) {
            controller.abort();
            continuations.delete(id);
        }
    }
}
function syncTranscript(branch) {
    const manager=tree.branches.get(branch)?.manager;
    if(!manager)return;
    notifications.confirm(manager);
    const scan = transcriptScans.get(branch);
    if (!scan) return;
    const entryCount = manager.getEntryCount();
    if (entryCount !== scan.entryIndex) {
        const entries = manager.getEntries();
        for (let index = scan.entryIndex; index < entries.length; index++) {
            const entry = entries[index];
            if ((entry.type === 'custom_message' || (entry.type === 'message' && entry.message?.role !== 'system')) && !reportedEntries.has(entry.id)) {
                scan.entries.push(entry);
            }
        }
        scan.entryIndex = entries.length;
    }
    const queue=transcriptQueues.get(branch)??[];
    for(const item of [...queue]){
        const index=scan.entries.findIndex(e=>{
            if(reportedEntries.has(e.id))return false;
            if(item.entryId !== undefined)return e.id === item.entryId;
            if(e.type==='custom_message'&&item.message.role==='custom')return e.customType===item.message.customType&&JSON.stringify(e.content)===JSON.stringify(item.message.content)&&JSON.stringify(e.details)===JSON.stringify(item.message.details);
            return e.type==='message'&&(e.message===item.message||JSON.stringify(e.message)===JSON.stringify(item.message));
        });
        if(index<0)continue;
        const [entry] = scan.entries.splice(index, 1);
        queue.splice(queue.indexOf(item),1);
        reportedEntries.add(entry.id);
        tree.tails.set(branch,manager.getLeafId());
        const message = item.delivery ? {...item.message, ascoutOrigin:item.origin, ascoutDelivery:item.delivery} :
            item.origin ? {...item.message, ascoutOrigin:item.origin} : item.message;
        void report({message:'transcript',branch_id:branch,entry:message,session_entry_id:entry.id});
    }
}
async function reportSessionHistory(branch, manager) {
    const entries = manager.getBranch().filter(entry => entry.type === 'message' && entry.message?.role !== 'system');
    const messages = entries.map(entry => entry.message);
    replacePredictedResults(branch, messages);
    for (const [index, entry] of entries.entries()) {
        reportedEntries.add(entry.id);
        await report({message:'session_history',branch_id:branch,entries:[messages[index]]});
    }
}
const runtimeTools = JSON.parse(process.env.ASCOUT_RUNTIME_TOOLS ?? '[]');
const capabilities = {
    preExecutionInterception:true,
    modelInferencePreExecutionInterception:true,
    subagentPreExecutionInterception:false,
    checkpointContinuation:true,
    independentCandidateSession:true,
    cancelCompletion:true,
    toolResultInjection:true,
};
let authority = tree.authority;
const host = createHost({socketPath, agentId, taskId, serviceName: 'ascout-pi'});
const {ascProxy, access, report, finishActions, toolContext} = host;
const {gate, actions} = access;
const pendingToolNames = new Map();
const key = (branch, operation) => JSON.stringify([branch,operation]);
const text = value => typeof value==='string'?value:JSON.stringify(value);

type ToolResultContent = ToolResultMessage['content'];
type ToolResultBody = Pick<ToolResultMessage, 'content' | 'details' | 'usage' | 'nestedCalls' | 'durationMs'>
    & Partial<Pick<ToolResultMessage, 'isError' | 'timestamp'>>;

function isToolResultBlock(value: unknown): value is ToolResultContent[number] {
    if (!value || typeof value !== 'object') return false;
    const block = value as Record<string, unknown>;
    if (block.type === 'text') return typeof block.text === 'string';
    return block.type === 'image' && typeof block.mimeType === 'string' && typeof block.data === 'string';
}

function isToolResultBody(value: unknown): value is ToolResultBody {
    if (!value || typeof value !== 'object' || Array.isArray(value)) return false;
    const body = value as Record<string, unknown>;
    return (body.role === undefined || body.role === 'toolResult')
        && Array.isArray(body.content) && body.content.every(isToolResultBlock)
        && (body.isError === undefined || typeof body.isError === 'boolean');
}

function predictionResult(call: ToolCall, prediction: unknown): ToolResultMessage {
    const message: ToolResultMessage = {
        role: 'toolResult', toolCallId: call.id, toolName: call.name,
        content: [], isError: false, timestamp: Date.now(),
    };
    if (isToolResultBlock(prediction)) {
        message.content = [prediction];
    } else if (Array.isArray(prediction) && prediction.length && prediction.every(isToolResultBlock)) {
        message.content = prediction;
    } else if (isToolResultBody(prediction)) {
        message.content = prediction.content;
        message.isError = prediction.isError ?? false;
        if (typeof prediction.timestamp === 'number') message.timestamp = prediction.timestamp;
        if (typeof prediction.durationMs === 'number') message.durationMs = prediction.durationMs;
        if (prediction.details !== undefined) message.details = prediction.details;
        if (prediction.usage !== undefined) message.usage = prediction.usage;
        if (prediction.nestedCalls !== undefined) message.nestedCalls = prediction.nestedCalls;
    } else {
        message.content = [{type: 'text', text: text(prediction)}];
    }
    return message;
}
const pendingForkTriggers = new Map();
const workspaceOperations = new Map<string, {active: number; serial: number}>();
async function inWorkspace<T>(branch: string, run: (state: {active: number; serial: number}) => Promise<T>) {
    const state = workspaceOperations.get(branch) ?? {active: 0, serial: 0};
    workspaceOperations.set(branch, state);
    state.active++;
    state.serial++;
    try { return await run(state); }
    finally {
        if (--state.active === 0) workspaceOperations.delete(branch);
    }
}
const managedExecution = {
    operation: async (...args) => {
        const [branch, operation, name] = args;
        const callArgs = [...args];
        if (name === 'exec') {
            const triggerKey = key(branch, operation);
            const trigger = pendingForkTriggers.get(triggerKey);
            if (trigger) {
                pendingForkTriggers.delete(triggerKey);
                callArgs[3] = { ...(callArgs[3] ?? {}), fork_trigger: trigger };
            }
        }
        const run = () => toolContext(branch, operation, () => inWorkspace(branch, async state => {
            const execute = () => ascProxy.operation(...callArgs);
            if (name !== 'exec') return execute();
            const serial = state.serial;
            const sample = async () => {
                if (state.active !== 1 || state.serial !== serial || callArgs[5]?.aborted) return null;
                let output = '';
                try {
                    const result = await ascProxy.operation(branch, `workspace-sample-${randomUUID()}`, 'exec',
                        {command: workspaceFingerprintCommand, timeout: 1.5}, callArgs[4], callArgs[5], event => {
                            if (event.stream !== 'stderr' && event.bytes && output.length <= 65) {
                                output += Buffer.from(event.bytes).toString('utf8');
                            }
                        });
                    return state.active === 1 && state.serial === serial
                        ? workspaceFingerprintOutput(output, result.exit_code) : null;
                } catch { return null; }
            };
            return withWorkspaceFingerprint(callArgs[3]?.command, sample, execute, () => {
                executionResults.mergeEvidence(branch, operation, {workspace_unchanged: true});
            });
        }));
        const watchWrites = process.env.ASCOUT_ACTION_WRITES === '1' && WRITE_OPERATIONS.has(name);
        const watchReads = process.env.ASCOUT_ACTION_READS === '1' && READ_OPERATIONS.has(name);
        if (!watchWrites && !watchReads && name !== 'exec') return run();
        let writes, writesPostFork, reads, accesses;
        try {
            const result = await run();
            writes = result?.action_writes;
            writesPostFork = result?.action_writes_post_fork;
            reads = result?.action_reads;
            accesses = result?.action_net_accesses;
            return result;
        } catch (error) {
            accesses = error?.action_net_accesses;
            throw error;
        } finally {
            executionResults.recordOperation(branch, operation, watchWrites, writes, accesses, watchReads, reads, writesPostFork);
        }
    },
};
function tools(branch) {
    const detect=bytes=>require(resolve(root,'packages/coding-agent/src/utils/mime.ts')).detectSupportedImageMimeType(bytes);
    const builtins=environmentTools(managedExecution,branch,detect,taskId);
    return [...builtins,...runtimeTools.map(spec=>({...spec,label:spec.name,parameters:Type.Unsafe(spec.parameters),execute:async(operation,args,signal,onUpdate)=>{
        const value=await toolContext(branch,operation,()=>inWorkspace(branch,()=>ascProxy.execute(branch,operation,spec.name,args,{task_id:taskId,tool_call_id:operation},signal,onUpdate)));
        executionResults.set(branch,operation,value);
        return value.result?.content?value.result:{content:[{type:'text',text:text(value.result)}],details:undefined};
    }}))];
}
// Host tool fallbacks would bypass filesystem isolation.
const filesystemToolSelection={tools:['read','bash','edit','write',...runtimeTools.map(tool=>tool.name)]};
// Pi captures its model and thinking options before the asynchronous inference hook.
const promotedRequests = new WeakMap();
const forkRuntimes = new WeakMap();
function modelForkRuntime(runtime) {
    if (!runtime) return runtime;
    const existing = forkRuntimes.get(runtime);
    if (existing) return existing;
    const wrapped = new Proxy(runtime, {get(target, property) {
        if (property === 'streamSimple') return (model, context, options) => {
            // Pi's cache warmer checks the native session ID before this call.
            // Leave unrelated compaction and summary routing IDs alone.
            if (options?.sessionId && [...tree.branches.values()].some(({manager}) =>
                manager.getSessionId() === options.sessionId)) {
                options = {...options, sessionId: promptCacheSessionId};
            }
            const promoted = promotedRequests.get(context);
            if (!promoted) return target.streamSimple(model, context, options);
            promotedRequests.delete(context);
            return target.streamSimple(promoted.model, context, {...options, reasoning: promoted.reasoning});
        };
        const value = Reflect.get(target, property, target);
        return typeof value === 'function' ? value.bind(target) : value;
    }});
    forkRuntimes.set(runtime, wrapped);
    forkRuntimes.set(wrapped, wrapped);
    return wrapped;
}

async function beforeModelInference(branch, modelValue, context, signal) {
    const fork = modelForks.get(branch);
    parkedModels.add(branch);
    let actionId;
    try {
    if (fork && modelForks.get(branch) === fork) {
        await fork.session.setModel(fork.candidateModel);
        await fork.session.setThinkingLevel(fork.candidateThinking);
        modelValue = fork.candidateModel;
    }
    await gate.waitUntilClear(branch, signal, 'model', ['rebalanced', 'extent_reached']);
    appendPartialResults(branch);
    syncTranscript(branch);
    if(host.closing||cancelled.has(branch)||signal?.aborted)throw Error('Model inference cancelled before execution');
    const forkOperation = fork?.operation_id;
    const pending = actions.find(branch, 'model_inference');
    actionId = pending ?? forkOperation ?? `model-${nextAction++}`;
    const modelArguments={model:`${modelValue.provider}/${modelValue.id}`,message_count:context.messages.length};
    const disposition = await access.beforeAction({
        branch,
        workspace:tree.branches.get(branch)?.manager.getHeader().cwd,
        actionId,
        actionKind:'model_inference',
        name:'model',
        arguments:modelArguments,
        admit:()=>{
            if (branch===authority) {
                const current=sessions.get(branch).model ?? modelValue;
                modelArguments.model=`${current.provider}/${current.id}`;
            }
            return modelForks.get(branch)?.operation_id === undefined;
        },
        collectYield:()=>branch===authority && [...yieldCandidates.values()].includes(branch),
        checkpoint:()=>{
            const saved=sessions.get(branch).messages.slice(),manager=tree.branches.get(branch).manager;
            // The native branch index keeps its prediction entries for settlement.
            // Bind a checkpoint ending at that batch to the original entry.
            if (saved.at(-1)?.role === 'toolResult' && tree.accepted?.size) {
                const recorded=manager.buildSessionContext().messages.at(-1);
                const normalized=[recorded];
                if (recorded?.role === 'toolResult' && recorded.toolCallId === saved.at(-1).toolCallId) {
                    replacePredictedResults(branch,normalized);
                    if (normalized[0] !== recorded) saved[saved.length-1]=recorded;
                }
            }
            const checkpoint={kind:'checkpoint',adapter:'pi',opaqueId:`${branch}:${actionId}`};
            checkpoints.set(key(branch,actionId),{saved:Object.freeze(saved),checkpoint,treeTail:tree.assertCheckpoint(branch,saved),model:true});
            return checkpoint;
        },
        signal,
    });
    await executionBoundary(branch, signal, 'model');
    // Pi's running turn can hold a separate array captured before Promote.
    replacePredictedResults(branch, context.messages);
    // Queued deliveries also contain native session messages. Compare them after Pi converts them.
    const suppressedAssets = [];
    for (const input of acceptanceInputs.get(branch) ?? []) {
        const [message] = convertToLlm([typeof input === 'string'
            ? {role:'user', content:input, timestamp:Date.now()}
            : input]);
        const origin = captureModelRequests && typeof input !== 'string' ? deliveryOrigin(input) : undefined;
        if (message && !context.messages.some(existing => typeof input === 'string'
            ? existing.role === 'user' && existing.content === input
            : existing === message || JSON.stringify(existing) === JSON.stringify(message))) {
            if (origin) requestOrigins.set(message, origin);
            context.messages.push(message);
        } else if (message && origin) {
            suppressedAssets.push(origin);
        }
    }
    acceptanceInputs.delete(branch);

    if (fork && branch === authority && !modelForks.has(branch)) {
        const session=sessions.get(branch);
        promotedRequests.set(context,{model:session.model,
            reasoning:session.thinkingLevel === 'off' ? undefined : session.thinkingLevel});
    }
    actions.remove(branch, actionId);
    parkedModels.delete(branch);
    const reusedModelOutput = disposition.kind === 'reuse_model_output' ? disposition.model_output : undefined;
    if (reusedModelOutput) {
        const cp = checkpoints.get(key(branch, actionId));
        if (cp) cp.speculationSkipped = true;
    }
    const startedAt=Date.now();
    const queue=modelActions.get(branch)??[];
    const request_id = `request-${nextModelRequest++}`;
    const action={action_id:actionId,request_id,started_at_ms:startedAt,seen_message:false,reusedModelOutput:Boolean(reusedModelOutput)};
    queue.push(action);
    modelActions.set(branch,queue);
    await report({message:'action_started',task_id:taskId,branch_id:branch,action_id:actionId,action_kind:'model_inference',name:'model',arguments:modelArguments,timestamp_ms:startedAt});
    // Scope the guidance to this request. Promotion can release a parked hook.
    if (fork && branch !== authority && modelForks.get(branch) === fork && fork.candidateGuidance) {
        context.messages = [...context.messages, {role:'user', content:fork.candidateGuidance, timestamp:0}];
    }
    const assets = [];
    const messages = captureModelRequests ? context.messages.map(message => {
        const origin = requestOrigins.get(message);
        if (origin) assets.push({...origin, context_chars:typeof message.content === 'string'
            ? message.content.length : message.content.reduce((size, part) => size + (part.text?.length ?? 0), 0)});
        return {message, origin};
    }) : undefined;
    await report({message:'model_request', branch_id:branch, action_id:actionId, request_id, authority:branch===authority,
        synthetic:Boolean(reusedModelOutput), assets, suppressed_assets:suppressedAssets, messages,
        parameters:captureModelRequests ? {format:'pi', system:context.systemPrompt, tools:context.tools} : undefined});
    let streamEnded = false;
    const finish = async status=>{
        streamEnded = true;
        if(status==='succeeded')return;
        // Stream completion precedes message_end, which still needs the action ID.
        // Pi can emit a synthetic assistant message even if no stream event arrived.
        action.terminalStatus=status??(signal?.aborted?'cancelled':'failed');
    };
    if (reusedModelOutput) {
        const current = sessions.get(branch)?.model ?? modelValue;
        finish.syntheticMessage = {
            role: 'assistant', api: current.api, provider: current.provider, model: current.id,
            stopReason: reusedModelOutput.kind === 'tool_calls' ? 'toolUse' : 'stop',
            timestamp: startedAt,
            usage: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
                cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0}},
            content: reusedModelOutput.kind === 'tool_calls'
                ? reusedModelOutput.tool_calls.map((call, index) => ({
                    type: 'toolCall', id: `salvage-${actionId}-${index}`,
                    name: call.name, arguments: call.arguments,
                }))
                : [{type: 'text', text: reusedModelOutput.text}],
        };
    }
    let phase;
    const toolNames = [];
    const toolNamesByIndex = new Map();
    const content = {thinking: '', text: '', toolcall: ''};
    let sourceTruncated = false;
    let outputChars = 0;
    let lastReportAt = 0;
    let lastReportedChars = 0;
    const MAX_PARTIAL_CHARS = 32768;
    const MIN_INTERVAL_MS = 200;
    const MIN_CHAR_DELTA = 128;
    finish.onStreamEvent = event => {
        if (streamEnded || host.closing || cancelled.has(branch) || !event) return;
        let nextPhase;
        switch (event.type) {
            case 'thinking_start': case 'thinking_delta': nextPhase = 'thinking'; break;
            case 'text_start': case 'text_delta': nextPhase = 'text'; break;
            case 'toolcall_start': case 'toolcall_delta': case 'toolcall_end': nextPhase = 'toolcall'; break;
            default: return;
        }
        const phaseChanged = phase !== nextPhase;
        phase = nextPhase;
        let newToolName = false;
        let separator = '';
        if (phase === 'toolcall') {
            const index = event.contentIndex;
            const name = event.toolCall?.name ?? event.partial?.content?.[index]?.name;
            if (!toolNamesByIndex.has(index)) {
                toolNamesByIndex.set(index, undefined);
                if (content.toolcall) separator = '\n';
            }
            if (typeof name === 'string' && name && !toolNamesByIndex.get(index)) {
                toolNamesByIndex.set(index, name);
                toolNames.push(name);
                newToolName = true;
            }
        }
        const delta = typeof event.delta === 'string' ? event.delta : '';
        outputChars += delta.length;
        const chunk = separator + delta;
        const appended = chunk.slice(0, MAX_PARTIAL_CHARS - content[phase].length);
        const newlyTruncated = !sourceTruncated && appended.length < chunk.length;
        sourceTruncated ||= newlyTruncated;
        content[phase] += appended;
        const now = Date.now();
        if (phaseChanged || newToolName || newlyTruncated || ((delta || appended)
            && (now - lastReportAt >= MIN_INTERVAL_MS || outputChars - lastReportedChars >= MIN_CHAR_DELTA))) {
            lastReportAt = now;
            lastReportedChars = outputChars;
            void report({
                message: 'action_progress',
                task_id: taskId,
                branch_id: branch,
                action_id: actionId,
                action_kind: 'model_inference',
                output_chars: outputChars,
                approx_tokens: Math.ceil(outputChars / 4),
                output_tokens: event.partial?.usage?.output || undefined,
                phase,
                tool_names: [...toolNames],
                thinking: content.thinking || undefined,
                text: content.text || undefined,
                toolcall: content.toolcall || undefined,
                source_truncated: sourceTruncated,
                timestamp_ms: now,
            });
        }
    };
    return finish;
    } finally {
        if (actionId !== undefined) actions.remove(branch, actionId);
        parkedModels.delete(branch);
    }
}
function ensureToolWrapped(tool) {
    if (!tool || realToolExecutors.has(tool)) return;
    const rawExecute = tool.execute.bind(tool);
    realToolExecutors.set(tool, rawExecute);
    tool.execute = async (operation, args, signal, onUpdate, ...rest) => {
        const branch = claimToolBranch(operation, signal);
        if (!branch) return rawExecute(operation, args, signal, onUpdate, ...rest);
        await gate.waitUntilClear(branch, signal, 'tool', ['effect_gate', 'rebalanced', 'extent_reached']);
        if (cancelled.has(branch) || host.closing) throw Error('Branch execution interrupted');
        const actionKey = key(branch, operation);
        const simulation = simulatedTools.get(actionKey);
        if (simulation) {
            simulatedTools.delete(actionKey);
            signal?.throwIfAborted();
            const {result, adapter_id, op_id} = simulation;
            executionResults.set(branch, operation, {result, evidence: {simulated: true, adapter_id, op_id}});
            return Array.isArray(result?.content) ? result : {content: [{type: 'text', text: text(result)}], details: undefined, structuredContent: result};
        }
        const reuse = reusedToolResults.get(actionKey);
        if (!reuse) return rawExecute(operation, args, signal, onUpdate, ...rest);
        const {source, packed, remainder, origin} = reuse;
        if (!source) return rawExecute(operation, args, signal, onUpdate, ...rest);
        const evidence = {reused_tool_result:true, reused_tool_origin:origin};
        if (!remainder) {
            executionResults.set(branch, operation, {evidence});
            return structuredClone(source);
        }
        if (remainder.output_position === 'pipe') {
            let input: Buffer;
            if (packed !== undefined) {
                input = Buffer.from(packed);
            } else {
                const output = reusedToolText(source.content);
                const footer = `\n\nCommand exited with code ${(source.details as {exitCode?: number} | undefined)?.exitCode}`;
                input = Buffer.from(source.isError && output.endsWith(footer) ? output.slice(0, -footer.length) : output);
            }
            if (input.byteLength > 32 * 1024 * 1024) return rawExecute(operation, args, signal, onUpdate, ...rest);
            const result = await rawExecute(operation, {...args, ...remainder.arguments, input}, signal, onUpdate, ...rest);
            executionResults.mergeEvidence(branch, operation, evidence);
            return result;
        }
        const result = await rawExecute(operation, remainder.arguments, signal, onUpdate, ...rest);
        if (remainder.output_position === 'after' && result.isError) return result;
        executionResults.mergeEvidence(branch, operation, evidence);
        const before = remainder.output_position === 'before';
        const content = mergeReusedContent(source.content, result.content, remainder.output_position);
        const last = before ? result : source;
        return {...result, content, structuredContent: content.length === 1 && content[0].type === 'text'
            ? content[0].text : undefined, details: last.details, isError: last.isError};
    };
}

function install(session,branch) {
    const before=session.agent.beforeToolCall, after=session.agent.afterToolCall;
    session.agent.beforeToolCall=async(context,signal)=>{
        if(cancelled.has(branch))throw Error('Tool cancelled');
        const hookKey=key(branch,context.toolCall.id);
        pendingToolNames.set(hookKey, context.toolCall.name);
        try {
        await gate.waitUntilClear(branch, signal, 'tool', ['rebalanced', 'extent_reached', 'effect_gate']);
        await ascProxy.ensureEnvironment(branch, signal);
        await gate.waitUntilClear(branch, signal, 'tool', ['rebalanced', 'extent_reached', 'effect_gate']);
        if(cancelled.has(branch)||host.closing)throw Error('Candidate execution unavailable');
        const previous=await before?.(context,signal);
        if(previous?.block||signal?.aborted)return previous;
        let saved, checkpoint;
        const prepareCheckpoint=()=>{
            if(checkpoint)return checkpoint;
            syncTranscript(branch);
            saved=Object.freeze(session.messages.slice());
            checkpoint={kind:'checkpoint',adapter:'pi',opaqueId:`${branch}:${context.toolCall.id}:${saved.length}`};
            const treeTail=tree.assertCheckpoint(branch,saved);
            checkpoints.set(hookKey,{saved,checkpoint,treeTail});
            return checkpoint;
        };
        const point = (args) => ({
            branch,
            workspace:tree.branches.get(branch)?.manager.getHeader().cwd,
            actionId:context.toolCall.id,
            actionKind:'tool_execution',
            name:context.toolCall.name,
            arguments:args,
            admit:()=>!reusedToolResults.get(hookKey)?.source || reusedToolResults.get(hookKey)?.remainder != null,
            checkpoint:()=>{
                const checkpoint = prepareCheckpoint();
                Object.assign(checkpoints.get(hookKey), {toolAdmitted:true});
                return checkpoint;
            },
            signal,
        });
        let args = context.args;
        const disposition = await access.beforeAction(point(args));
        await executionBoundary(branch, signal, 'tool');
        const tool = (context.context?.tools ?? session.agent.state?.tools)?.find(tool => tool.name === context.toolCall.name);
        if (disposition.kind === 'allow' && disposition.fork_trigger) {
            pendingForkTriggers.set(hookKey, disposition.fork_trigger);
        }
        if (disposition.kind === 'simulated') {
            if (!tool) throw Error('Simulated tool is not present in the current tool loadout');
            simulatedTools.set(hookKey, disposition.simulation);
        }
        if (tool) {
            ensureToolWrapped(tool);
            registerToolBranch(context.toolCall.id, branch, signal);
        }
        const toolCheckpoint=prepareCheckpoint();
        actions.remove(branch, context.toolCall.id);
        await report({message:'action_started',task_id:taskId,branch_id:branch,action_id:context.toolCall.id,action_kind:'tool_execution',name:context.toolCall.name,arguments:args,checkpoint:toolCheckpoint,timestamp_ms:Date.now()});
        return previous;
        } catch(error) {
            actions.remove(branch, context.toolCall.id);
            unregisterToolBranch(context.toolCall.id, branch, signal);
            executionResults.delete(branch, context.toolCall.id);
            simulatedTools.delete(hookKey);
            pendingForkTriggers.delete(hookKey);
            throw error;
        }
    };
    session.agent.afterToolCall=async(context,signal)=>{
        const resultKey = key(branch,context.toolCall.id);
        unregisterToolBranch(context.toolCall.id, branch, signal);
        simulatedTools.delete(resultKey);
        pendingForkTriggers.delete(resultKey);
        const reuse = reusedToolResults.get(resultKey);
        const previous=reuse?.source ? undefined : await after?.(context,signal);
        const content=previous?.content??context.result.content,isError=previous?.isError??context.isError;
        const details=previous?.details??context.result.details;
        const result={role:'toolResult',toolCallId:context.toolCall.id,toolName:context.toolCall.name,content:structuredClone(content),details:structuredClone(details),isError,timestamp:Date.now()};
        const checkpoint = publishToolResult(resultKey, result);
        if(checkpoint){
            const execution=executionResults.take(branch, context.toolCall.id);
            const actionResult=formatToolActionResult({
                toolName:context.toolCall.name,
                args:context.args ?? {},
                content,
                isError,
                details:details ?? null,
                runtimeResult:execution?.result,
            });
            if (host.takeReportedAction(branch, context.toolCall.id)) {
                const status = signal?.aborted ? 'cancelled' : isError ? 'failed' : 'succeeded';
                if (status !== 'cancelled' && checkpoint.toolAdmitted && !checkpoint.speculationSkipped) {
                    gate.block(branch, 'result_arbitration', context.toolCall.id, 'model');
                }
                await report({message:'action_finished',task_id:taskId,branch_id:branch,action_id:context.toolCall.id,action_kind:'tool_execution',status,result:actionResult,evidence:reuse ? {...execution?.evidence, reused_tool_result:true} : execution?.evidence,timestamp_ms:Date.now()});
            }
        }
        return previous;
    };
    session.subscribe(event=>{
        if (event.type === 'agent_end') appendPartialResults(branch);
        if(event.type==='message_start'&&event.message.role==='assistant'){
            const action=modelActions.get(branch)?.find(action=>!action.seen_message);
            if(action)action.seen_message=true;
        }
        if(event.type==='message_update'&&event.assistantMessageEvent.type==='text_delta')void report({message:'output',branch_id:branch,text:event.assistantMessageEvent.delta});
        if(event.type==='message_end'&&event.message.role!=='system'){
            if(event.message.role==='toolResult'){
                const resultKey = key(branch,event.message.toolCallId);
                // Pi also emits tool results for calls that never ran the tool hooks.
                publishToolResult(resultKey, event.message);
                reusedToolResults.delete(resultKey);
            }
            const queue=transcriptQueues.get(branch)??[];
            queue.push({message:event.message});transcriptQueues.set(branch,queue);
            queueMicrotask(() => {
                syncTranscript(branch);
                if (event.message.role === 'toolResult') appendPartialResults(branch);
            });
            if(event.message.role==='assistant'){
                const pending=modelActions.get(branch),index=pending?.findIndex(action=>action.seen_message)??-1;
                const action=index>=0?pending.splice(index,1)[0]:undefined;
                if(pending?.length===0)modelActions.delete(branch);
                if(action) {
                    const id = key(branch, action.action_id);
                    const checkpoint = checkpoints.get(id) ?? {};
                    checkpoint.assistant = structuredClone(event.message);
                    checkpoints.set(id, checkpoint);
                }
                const status = action?.terminalStatus ?? (event.message.stopReason==='aborted'?'cancelled':event.message.stopReason==='error'?'failed':'succeeded');
                if(action){
                    const fork = modelForks.get(branch);
                    if (fork) delete fork.operation_id;
                    const content=structuredClone(event.message.content);
                    const tool_calls=content.filter(part=>part.type==='toolCall');
                    const checkpoint = checkpoints.get(key(branch, action.action_id));
                    const hasLiveCandidate = branch === authority && tool_calls.length > 0
                        && [...sessions.keys()].some(id => id !== authority && !cancelled.has(id));
                    const arbitration_waiting = Boolean((checkpoint?.model && !checkpoint.speculationSkipped)
                        || hasLiveCandidate
                        || (branch === authority && tool_calls.some(call => retainedToolResults.hasTool(call.name))));
                    if (arbitration_waiting) gate.block(branch, 'result_arbitration', action.action_id);
                    const evidence = {tool_calls, arbitration_waiting, ...(action.reusedModelOutput ? {reused_model_output: true} : {})};
                    void report({message:'action_finished',task_id:taskId,branch_id:branch,action_id:action.action_id,action_kind:'model_inference',status,result:{content,tool_calls,model:`${event.message.provider}/${event.message.model}`,usage:event.message.usage},evidence,timestamp_ms:Date.now()});
                }
                const started_at_ms=Number.isFinite(event.message.timestamp)?event.message.timestamp:(action?.started_at_ms??Date.now());
                const duration_ms=Number.isFinite(event.message.durationMs)?event.message.durationMs:Math.max(0,Date.now()-started_at_ms);
                void report({message:'usage',branch_id:branch,action_id:action?.action_id??null,request_id:action?.request_id,status,synthetic:action?.reusedModelOutput,started_at_ms,finished_at_ms:started_at_ms+duration_ms,model:event.message.model,thinking_level:event.message.thinkingLevel,usage:event.message.usage??{}});
            }
        }
    });
}
async function runCheckpointTools(session, branch, assistant) {
    const {runToolCall} = require(resolve(root, 'packages/agent/src/index.ts'));
    const controller = new AbortController();
    try {
        const calls = assistant.content.filter(part => part.type === 'toolCall');
        await Promise.all(calls.map(async toolCall => {
            const outcome = await runToolCall(toolCall, {
                tools: session.agent.state.tools, assistantMessage: assistant,
                context: {messages: session.messages, tools: session.agent.state.tools},
                signal: controller.signal, beforeToolCall: session.agent.beforeToolCall,
                afterToolCall: session.agent.afterToolCall,
            });
            if (controller.signal.aborted) return;
            const message = {role: 'toolResult', toolCallId: toolCall.id, toolName: toolCall.name,
                content: outcome.result.content, isError: outcome.isError, timestamp: Date.now()};
            const entry = tree.append(branch, message);
            reportedEntries.add(entry);
            session.agent.state.messages = tree.context(branch).messages;
            await report({message: 'transcript', branch_id: branch, entry: message, session_entry_id: entry});
        }));
        if (!controller.signal.aborted) await continueSession(session);
    } finally {
    }
}

function partialMessages(source, id, options = {}) {
    const {include_assistant_text = false, include_thinking = false} = options;
    const checkpoint = checkpoints.get(key(source,id));
    const history = sessions.get(source)?.messages ?? [];
    const tool = history.findLast(message => message.role === 'toolResult' && message.toolCallId === id)
        ?? checkpoint?.result;
    if (tool) {
        const assistant = history.findLast(message => message.role === 'assistant'
            && message.content.some(part => part.type === 'toolCall' && part.id === id));
        const call = assistant?.content.find(part => part.type === 'toolCall' && part.id === id);
        if (call) {
            const retained = assistant.content.filter(part =>
                part === call || (include_assistant_text && part.type === 'text')
                    || (include_thinking && part.type === 'thinking'));
            return structuredClone([{...assistant, content:retained}, tool]);
        }
    }
    const assistant = checkpoint?.assistant;
    const content = assistant?.content.filter(part => part.type === 'text');
    return content?.some(part => part.text.trim()) ? structuredClone([{...assistant, content}]) : undefined;
}

function appendPartialResults(parent, command?, source?) {
    const session = sessions.get(parent);
    if (!session) return;
    const queue = partialDeliveries.get(parent) ?? [];
    if (command) {
        const reused = new Set((command.reuse_tool_result ?? []).flatMap(mapping => reuseSourceIds(source, mapping))
            .filter(item => item.branch_id === source).map(item => item.action_id));
        for (const item of command.results ?? []) {
            if (!reused.has(item.id)) queue.push({id:item.id, notification:item.notification,
                messages:partialMessages(source, item.id, item), commandId:command.command_id, source});
        }
        if (command.notification !== undefined) queue.push({notification:command.notification, commandId:command.command_id});
    }
    if (!queue.length) return;
    const deliveries = SessionTree.appendPartialResults(session, queue);
    if (!deliveries) {
        partialDeliveries.set(parent, queue);
        return;
    }
    partialDeliveries.delete(parent);
    for (const {message, delivery} of deliveries) {
        if (delivery) requestOrigins.set(message, delivery);
    }
    const messages = deliveries.map(item => item.message);
    const manager = session.sessionManager;
    session.agent.state.messages = [...session.agent.state.messages, ...messages];
    const pending = actions.find(parent, 'model_inference');
    const checkpoint = pending === undefined ? undefined : checkpoints.get(key(parent, pending));
    if (checkpoint) {
        checkpoint.saved = Object.freeze([...checkpoint.saved, ...messages]);
        checkpoint.treeTail = manager.getLeafId();
    }
    if (parkedModels.has(parent)) {
        acceptanceInputs.set(parent, [...(acceptanceInputs.get(parent) ?? []), ...messages]);
    }
    transcriptQueues.set(parent, [...(transcriptQueues.get(parent) ?? []), ...deliveries]);
    syncTranscript(parent);
}

function reusedToolResult(branch: string, action: string): ToolResultMessage | undefined {
    return checkpoints.get(key(branch, action))?.result
        ?? sessions.get(branch)?.messages.findLast(
            message => message.role === 'toolResult' && message.toolCallId === action)
        ?? retainedToolResults.get(key(branch, action));
}

function prepareReusedToolResult(branch: string, parent: string, mapping: ToolReuse, commandId: string) {
    const {target_action_id, model_action_id} = mapping;
    const pendingTool = actions.find(parent, 'tool_execution');
    const pendingToolName = pendingTool === undefined ? undefined : pendingToolNames.get(key(parent, pendingTool));
    const target = checkpoints.get(key(parent, model_action_id))?.assistant?.content.find(
        part => part.type === 'toolCall' && part.id === target_action_id)
        ?? (pendingTool === target_action_id
            ? {type:'toolCall' as const, id:target_action_id, name:pendingToolName}
            : undefined);
    if ((!gate.has(parent, 'result_arbitration', model_action_id) && pendingTool !== target_action_id) || !target
        || (mapping.output_position === 'pipe' && (target.type !== 'toolCall' || target.name !== 'bash'))) {
        throw Error('Accepted tool result pairing unavailable');
    }
    const ids = reuseSourceIds(branch, mapping);
    const sources = ids.map(id => {
        const result = reusedToolResult(id.branch_id, id.action_id);
        if (!result || (mapping.output_position === 'before' && result.isError)) {
            throw Error('Accepted tool result pairing unavailable');
        }
        return {...id, result};
    });
    if (mapping.derived_output !== undefined) {
        const derived = typeof mapping.derived_output === 'string'
            ? {text: mapping.derived_output, isError: false, exitCode: undefined}
            : {text: mapping.derived_output.text, isError: mapping.derived_output.is_error ?? false, exitCode: mapping.derived_output.exit_code};
        return {source: {role:'toolResult', toolCallId:target_action_id, toolName:target.name,
            timestamp:Date.now(), content:[{type:'text', text:derived.text}], isError:derived.isError,
            ...(derived.exitCode === undefined ? {} : {details:{exitCode:derived.exitCode}})},
            remainder: undefined, origin: {command_id:commandId, sources:reuseSourceIds(branch, mapping)}};
    }
    const remainder = mapping.arguments ? mapping : undefined;
    if (!mapping.arguments && ids.length === 1) {
        return {source: {...structuredClone(sources[0].result), toolCallId: target_action_id}, remainder,
            origin: {command_id:commandId, sources:ids}};
    }
    // Snapshot into the Authority cache before acknowledging Promote: donors can now be released.
    const packed = packReuseSources(sources);
    const {timestamp} = sources[0].result;
    const source: ToolResultMessage | undefined = packed === undefined ? undefined : {
        role:'toolResult', toolCallId:target_action_id, toolName:target.name, timestamp,
        content:[{type:'text', text:packed}], isError:sources.some(item => item.result.isError),
    };
    return {source, packed, remainder, origin: {command_id:commandId, sources:ids}};
}

async function runBuiltIn(session, branch, name, argument) {
    const runtime = session.modelRuntime;
    const ui = interaction.context(branch);
    switch (name) {
        case 'model': {
            let pattern = argument;
            if (!pattern) {
                const choices = (await runtime.getAvailable()).map(model => `${model.provider}/${model.id}`);
                if (!choices.length) throw Error('No available models. Use /login <provider> to configure authentication.');
                pattern = await ui.select('Select model', choices);
                if (pattern === undefined) break;
            }
            const resolved = resolveCliModel({cliModel:pattern, cliThinking:session.thinkingLevel, modelRuntime:runtime});
            if (resolved.error || !resolved.model) throw Error(resolved.error ?? 'Unknown model');
            await session.setModel(resolved.model);
            model = resolved.model;
            return `Model changed to ${model.provider}/${model.id}`;
        }
        case 'thinking': {
            const levels = session.getAvailableThinkingLevels();
            const level = argument || await ui.select('Select thinking level', levels);
            if (level === undefined) break;
            if (!levels.includes(level)) throw Error(`Available thinking levels: ${levels.join(', ')}`);
            session.setThinkingLevel(level);
            return `Thinking level: ${session.thinkingLevel}`;
        }
        case 'compact': {
            await session.compact(argument || undefined);
            return 'Session compacted';
        }
        case 'login': {
            // Credentials must go through a masked prompt, never the command transcript.
            const choices = runtime.getProviders().filter(provider => provider.auth.apiKey?.login).map(provider => provider.id);
            if (!choices.length) throw Error('No providers support API-key login');
            const provider = argument || await ui.select('Select provider for API-key login', choices);
            if (provider === undefined) break;
            if (!choices.includes(provider)) throw Error('Choose a supported provider with /login (do not put an API key in the command)');
            let dismissed = false;
            try {
                await runtime.login(provider, 'api_key', {
                    prompt: async prompt => {
                        const opts = {signal:prompt.signal};
                        const answer = prompt.type === 'select'
                            ? await ui.select(prompt.message, prompt.options.map(option => option.id), opts)
                            : await ui.secret(prompt.message, prompt.placeholder, opts);
                        if (answer !== undefined) {
                            if (prompt.type !== 'select' && /^\s*!|\$/.test(answer)) {
                                throw Error('Enter a literal API key, not a command or environment reference');
                            }
                            return answer;
                        }
                        dismissed = true;
                        throw Error('Login cancelled');
                    },
                    notify: event => { if (event.type === 'info' || event.type === 'progress') ui.notify(event.message); },
                });
            } catch (error) {
                if (dismissed) break;
                throw error;
            }
            if (!session.model) {
                const available = await runtime.getAvailable(provider);
                const selected = available.find(model => model.id === defaultModelPerProvider[provider]) ?? available[0];
                if (selected) { await session.setModel(selected); model = selected; }
            }
            return `Authentication saved for ${provider}`;
        }
        case 'logout': {
            const choices = (await runtime.listCredentials()).map(credential => credential.providerId);
            if (!choices.length) return 'No saved provider credentials';
            const provider = argument || await ui.select('Select provider to log out', choices);
            if (provider === undefined) break;
            if (!choices.includes(provider)) throw Error('No saved credentials for that provider');
            await runtime.logout(provider);
            return `Saved authentication removed for ${provider}`;
        }
    }
    return `/${name} cancelled`;
}

function executePrompt(session, branch, prompt) {
    const [, name, argument = ''] = /^\/(\S+)(?:\s+([\s\S]*))?$/.exec(prompt.trim()) ?? [];
    if (!builtInNames.has(name)) {
        executeTurn(session, branch, () => session.prompt(prompt, {streamingBehavior:'followUp'}), prompt);
        return;
    }
    const entry = {role:'user', content:prompt, timestamp:Date.now(), id:randomUUID()};
    executeTurn(session, branch, async () => {
        await report({message:'transcript', branch_id:branch, entry});
        const result = await runBuiltIn(session, branch, name, argument);
        await report({message:'transcript', branch_id:branch, entry:{role:'assistant', content:result, id:randomUUID(), timestamp:Date.now()}});
    });
}

function completeTurn(branch) {
    if (branch === authority && !host.closing) tree.settle();
    return report({message:'turn_completed',branch_id:branch});
}

async function run(session,branch,operation,prompt) {
    let failure;
    const priorMessages = new Set(session.messages);
    try {
        try { await operation(); }
        finally { parkedModels.delete(branch);appendPartialResults(branch);syncTranscript(branch);await finishActions(branch,cancelled.has(branch)||aborting.has(branch)?'cancelled':'failed'); }
    } catch (error) {
        failure = String(error instanceof Error ? error.message : error);
    }
    if (restartingCandidates.has(branch)) return;
    const last = session.messages.findLast(message => message.role === 'assistant');
    const nativeError = last?.stopReason === 'error' && !priorMessages.has(last);
    if (nativeError) failure = last.errorMessage ?? failure ?? 'Model failed';
    if (failure !== undefined) {
        const isAuthority = branch === authority;
        if (isAuthority && !nativeError) {
            // Preflight can fail before Pi records the user turn. Keep display-only
            // entries out of native session history and subsequent model context.
            if (prompt !== undefined && !session.messages.some(message => message.role === 'user' && !priorMessages.has(message))) {
                await report({message:'transcript',branch_id:branch,entry:{role:'user',content:prompt,id:randomUUID(),timestamp:Date.now()}});
            }
            await report({message:'transcript',branch_id:branch,entry:{role:'assistant',stopReason:'error',errorMessage:failure,id:randomUUID(),timestamp:Date.now()}});
        }
        await report({message:isAuthority ? 'turn_failed' : 'branch_failed',branch_id:branch,reason:failure});
    }
    await completeTurn(branch);
}
// A turn can await a later command, so the queue only orders its setup.
function executeTurn(session,branch,operation,prompt?) {
    const task=run(session,branch,async()=>{await extensionBindings.get(branch);if(cancelled.has(branch)||host.closing) return;await operation()},prompt);
    host.track(task);
    const running=branchTasks.get(branch)??new Set();running.add(task);branchTasks.set(branch,running);
    void task.finally(()=>{running.delete(task);if(!running.size)branchTasks.delete(branch)}).catch(()=>ascProxy.destroy());
}
async function handle(command) {
    const branch=command.branch_id;
    if(!['start_candidate','promote'].includes(command.command))await access.control(command);
    switch(command.command){
        case 'model': {
            try {
                if(branch!==authority)throw Error('Only the authority accepts model changes');
                const session=sessions.get(branch);if(!session)throw Error('Session missing');
                if(branchTasks.has(branch)||host.hasPendingSetups)throw Error('Model change requires an idle authority');
                const resolved=resolveCliModel({cliModel:command.model,cliThinking:session.thinkingLevel,modelRuntime:session.modelRuntime});
                if(resolved.error||!resolved.model)throw Error(resolved.error??'Unknown model');
                await session.setModel(resolved.model);model=resolved.model;
                await report({message:'model_changed',branch_id:branch,model:command.model,error:null});
            } catch(error){await report({message:'model_changed',branch_id:branch,model:command.model,error:String(error.message)});}
            return;
        }
        case 'continue_candidate': {
            const session = sessions.get(branch);
            if (branch === authority || !session || cancelled.has(branch)) throw Error('Candidate unavailable');
            const resolved = command.model === undefined ? undefined : resolveCliModel({
                cliModel:command.model, cliThinking:command.thinking ?? session.thinkingLevel, modelRuntime:session.modelRuntime,
            });
            if (resolved && (resolved.error || !resolved.model)) throw Error(resolved.error ?? 'Unknown model');
            const running = branchTasks.get(branch);
            if (running && gate.has(branch, 'extent_reached')) {
                restartingCandidates.add(branch);
                aborting.add(branch);
                try {
                    const stopped = session.abort();
                    actions.cancel(branch);
                    await stopped;
                    await Promise.allSettled([...running]);
                } finally {
                    aborting.delete(branch);
                    restartingCandidates.delete(branch);
                }
            } else if (running) {
                await Promise.allSettled([...running]);
            }
            if (cancelled.has(branch) || host.closing) return;
            if (resolved) await session.setModel(resolved.model);
            if (command.thinking !== undefined) await session.setThinkingLevel(command.thinking);
            const fork = modelForks.get(branch);
            if (fork) {
                fork.candidateModel = session.model;
                fork.candidateThinking = session.thinkingLevel;
                fork.candidateGuidance = undefined;
                fork.operation_id = undefined;
            }
            gate.release(branch, 'extent_reached');
            executeTurn(session, branch, () => command.candidate_guidance === undefined
                ? continueSession(session)
                : session.prompt(command.candidate_guidance, {streamingBehavior:'followUp'}));
            return;
        }
        case 'local_policy':
            return;
        case 'start_branch': {
            if(command.role==='authority'){authority=branch;tree.adoptAuthority(branch)}
            const manager=tree.createBranch(branch,command.workspace,tree.manager,nativeReference ? nativeTail : tree.tail(branch)??tree.manager.getLeafId());
            const {session}=await createAgentSession({...filesystemToolSelection,cwd:command.workspace,sessionManager:manager,model,modelRuntime,thinkingLevel,customTools:tools(branch),beforeModelInference:(modelValue,context,signal)=>beforeModelInference(branch,modelValue,context,signal)});
            bindInteraction(session,branch);
            if(host.closing||cancelled.has(branch)){sessions.set(branch,session);await stopSession(branch);return}
            await report({message:'branch_created',branch_id:branch});
            if(nativeReference){
                // branch_started opens input, so restore history first.
                await reportSessionHistory(branch,manager);
            }
            await report({message:'branch_started',branch_id:branch});
            await report({message:'branch_ready',branch_id:branch});
            if(command.prompt)executePrompt(session,branch,command.prompt);
            return;
        }
        case 'prompt': {
            if(branch!==authority)throw Error('Only the authority accepts user input');
            const session=sessions.get(branch);if(!session)throw Error('Session missing');
            tree.readOnlyUntilPrompt=false;
            interaction.resume(branch);
            executePrompt(session,branch,command.prompt);
            return;
        }
        case 'start_candidate': {
            const parent=sessions.get(command.parent_branch_id),checkpoint=checkpoints.get(key(command.parent_branch_id,command.operation_id));
            if(!parent||!checkpoint||checkpoint.checkpoint.adapter!==command.checkpoint?.adapter||checkpoint.checkpoint.kind!==command.checkpoint?.kind||checkpoint.checkpoint.opaqueId!==command.checkpoint?.opaqueId)throw Error('Candidate requires its parent and registered checkpoint');
            checkpoint.speculationSkipped = false;
            const source = tree.branches.get(command.parent_branch_id).manager;
            const modelPrediction = command.prediction == null;
            const options = command.model_options;
            const createCandidateSession = async manager => {
                const candidateThinking = options?.thinking ?? parent.thinkingLevel;
                if (options?.thinking !== undefined && (typeof candidateThinking !== 'string' || !candidateThinking.trim())) throw Error('Invalid candidate thinking level');
                let candidateModel = parent.model;
                if (options?.model !== undefined) {
                    const resolved = resolveCliModel({cliModel:options.model,cliThinking:candidateThinking,modelRuntime:parent.modelRuntime});
                    if (resolved.error || !resolved.model) throw Error(resolved.error ?? 'Unknown predictor model');
                    candidateModel = resolved.model;
                }
                await access.control(command);
                const {session} = await createAgentSession({...filesystemToolSelection,cwd:command.workspace,
                    sessionManager:manager,model:candidateModel,modelRuntime:parent.modelRuntime,
                    thinkingLevel:candidateThinking,customTools:tools(branch),
                    beforeModelInference:(modelValue,context,signal)=>beforeModelInference(branch,modelValue,context,signal)});
                bindInteraction(session,branch);
                if (options && !host.closing && !cancelled.has(branch)) {
                    modelForks.set(branch,{authorityModel:parent.model,authorityThinking:parent.thinkingLevel,
                        candidateModel,candidateThinking,candidateGuidance:options.candidate_guidance,
                        operation_id:modelPrediction && checkpoint.model ? command.operation_id : undefined,session});
                }
                return session;
            };
            if(modelPrediction){
                const tail = checkpoint.model ? checkpoint.treeTail : source.getEntry(checkpoint.treeTail)?.parentId ?? null;
                const manager=tree.branches.get(branch)?.manager??tree.createBranch(branch,command.workspace,source,tail,false);
                const session = await createCandidateSession(manager);
                if(host.closing||cancelled.has(branch)){await stopSession(branch);return}
                await report({message:'branch_created',branch_id:branch});await report({message:'branch_started',branch_id:branch});await report({message:'branch_ready',branch_id:branch});
                executeTurn(session,branch,()=>continueSession(session));return;
            }
            if(command.prediction?.kind === 'predicted_tool_calls') {
                const calls = command.prediction.tool_calls;
                if (!Array.isArray(calls) || !calls.length || calls.some(call =>
                    typeof call?.name !== 'string' || !call.name || !call.arguments ||
                    typeof call.arguments !== 'object' || Array.isArray(call.arguments))) {
                    throw Error('Invalid predicted tool calls');
                }
                const manager = tree.branches.get(branch)?.manager ??
                    tree.createBranch(branch, command.workspace, source, checkpoint.treeTail, false);
                const session = await createCandidateSession(manager);
                if (host.closing || cancelled.has(branch)) { await stopSession(branch); return; }
                const assistant = {role: 'assistant', api: parent.model.api, provider: parent.model.provider,
                    model: parent.model.id, stopReason: 'toolUse', timestamp: Date.now(),
                    usage: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
                        cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0}},
                    content: calls.map((call, index) => ({type: 'toolCall', id: `pred-${branch}-${index}`,
                        name: call.name, arguments: call.arguments}))};
                // This path starts at the model checkpoint. Its synthetic assistant and
                // real tool results stay together when the candidate is adopted.
                const entry = tree.append(branch, assistant);
                reportedEntries.add(entry);
                session.agent.state.messages = tree.context(branch).messages;
                await report({message: 'branch_created', branch_id: branch});
                await report({message: 'transcript', branch_id: branch, entry: assistant, session_entry_id: entry});
                await report({message: 'branch_started', branch_id: branch});
                await report({message: 'branch_ready', branch_id: branch});
                executeTurn(session, branch, () => runCheckpointTools(session, branch, assistant));
                return;
            }
            const targetCallId = checkpoint.toolCallId ?? command.operation_id;
            let checkpointIdx = -1;
            for (let i = checkpoint.saved.length - 1; i >= 0; i--) {
                const message = checkpoint.saved[i];
                if (message.role === 'assistant' && message.content?.some(p => p.type === 'toolCall' && p.id === targetCallId && p.name === command.tool_name)) {
                    checkpointIdx = i;
                    break;
                }
            }
            if (checkpointIdx < 0) throw Error('Invalid pending checkpoint');
            const checkpointMessage = checkpoint.saved[checkpointIdx];
            const calls: ToolCall[] = checkpointMessage.content.filter(p => p.type === 'toolCall');
            const targetPart = calls.find(p => p.id === targetCallId)!;
            const completedIds = new Set<string>();
            for (let i = checkpointIdx + 1; i < checkpoint.saved.length; i++) {
                if (checkpoint.saved[i].role === 'toolResult') completedIds.add(checkpoint.saved[i].toolCallId);
            }
            const pendingSiblings = pendingSiblingCalls(calls, targetCallId, part => part.id, completedIds);
            const predicted = predictionResult(targetPart, command.prediction);
            const manager=tree.branches.get(branch)?.manager??tree.createBranch(branch,command.workspace,source,checkpoint.treeTail,false);
            const session = await createCandidateSession(manager);
            if(host.closing||cancelled.has(branch)){await stopSession(branch);return}
            if (pendingSiblings.length === 0) {
                const entryId = tree.append(branch, predicted);
                reportedEntries.add(entryId);
                session.agent.state.messages = tree.context(branch).messages;
                tree.inputs.set(branch,{parent:command.parent_branch_id,operation:command.operation_id,checkpoint:checkpoint.treeTail,prediction:entryId,pairedTail:entryId,operations:[targetCallId]});
                await report({message:'branch_created',branch_id:branch});
                await report({message:'transcript',branch_id:branch,entry:predicted,session_entry_id:entryId});
                await report({message:'branch_started',branch_id:branch});
                await report({message:'branch_ready',branch_id:branch});
                executeTurn(session,branch,()=>continueSession(session));return;
            }
            await report({message:'branch_created',branch_id:branch});
            await report({message:'branch_started',branch_id:branch});
            await report({message:'branch_ready',branch_id:branch});
            executeTurn(session, branch, async () => {
                const {runToolCall} = require(resolve(root, 'packages/agent/src/index.ts'));
                const contController = new AbortController();
                continuations.set(branch, contController);
                const pairedEntryIds: string[] = [];
                const pairedOps: string[] = [];
                try {
                    await runTurnContinuation<ToolCall, ToolResultMessage>({
                        targetCall: targetPart,
                        pendingSiblings,
                        signal: contController.signal,
                        predictedResult: () => predicted,
                        runSiblingCall: async part => {
                            const outcome = await runToolCall(part, {
                                tools: session.agent.state.tools, assistantMessage: checkpointMessage,
                                context: {messages: session.messages, tools: session.agent.state.tools},
                                signal: contController.signal, beforeToolCall: session.agent.beforeToolCall,
                                afterToolCall: session.agent.afterToolCall,
                            });
                            return {
                                role: 'toolResult',
                                toolCallId: part.id,
                                toolName: part.name,
                                content: outcome.result.content,
                                isError: outcome.isError,
                                timestamp: Date.now(),
                            };
                        },
                        recordResult: async (part, message) => {
                            const entryId = tree.append(branch, message);
                            reportedEntries.add(entryId);
                            session.agent.state.messages = tree.context(branch).messages;
                            pairedEntryIds.push(entryId);
                            pairedOps.push(part.id);
                            await report({message: 'transcript', branch_id: branch, entry: message, session_entry_id: entryId});
                        },
                    });
                    if (pairedEntryIds.length) {
                        const predIdx = pairedOps.indexOf(targetCallId);
                        tree.inputs.set(branch, {
                            parent: command.parent_branch_id,
                            operation: command.operation_id,
                            checkpoint: checkpoint.treeTail,
                            prediction: predIdx >= 0 ? pairedEntryIds[predIdx] : undefined,
                            pairedTail: pairedEntryIds.at(-1),
                            operations: pairedOps,
                        });
                    }
                    if (!contController.signal.aborted && !cancelled.has(branch) && !host.closing) {
                        await continueSession(session);
                    }
                } finally {
                    if (continuations.get(branch) === contController) continuations.delete(branch);
                }
            });
            return;
        }
        case 'pause':
        case 'resume':
            return;
        case 'deliver_results':
            if (branch === authority || cancelled.has(branch) || !sessions.has(branch)) throw Error('Candidate unavailable');
            appendPartialResults(branch, command, command.source_branch_id);
            syncTranscript(branch);
            return;
        case 'resolve_pending': {
            if (['suspend', 'deny', 'reuse_model_output'].includes(command.outcome?.phase)) return;
            if(command.outcome===undefined)return;
            if(command.outcome?.phase==='execute'){
                const actionKey=key(branch,command.operation_id);
                const checkpoint=checkpoints.get(actionKey);
                if(checkpoint&&command.outcome.speculation_skipped)checkpoint.speculationSkipped=true;
                if(!command.outcome.fork_trigger)actions.release(branch, command.operation_id);
                return;
            }
            if (command.outcome?.phase === 'continue' || command.outcome?.phase === 'notify') {
                if (command.outcome.yield_candidate && !cancelled.has(command.outcome.yield_candidate)) {
                    yieldCandidates.set(command.outcome.yield_candidate, branch);
                }
                if (command.outcome.results?.length) {
                    appendPartialResults(branch, {results:command.outcome.results, command_id:command.command_id}, command.outcome.source_branch_id);
                }
                if (command.outcome.notification) {
                    const notification = command.outcome.notification;
                    const pending = actions.find(branch, 'model_inference');
                    try {
                        await notifications.accept(sessions.get(branch), {...command, notification},
                            () => appendPartialResults(branch, {command_id:command.command_id, notification}));
                    } catch (error) {
                        await report({message:'adapter_capability_gap',branch_id:branch,capability:'notification',status:'failed',reason:`${command.command_id}: ${error}`});
                        if (pending !== undefined) {
                            actions.cancel(branch, error instanceof Error ? error : Error(String(error)));
                            throw error;
                        }
                    }
                }
                if (command.outcome?.phase === 'continue') {
                    try {
                        const runner = sessions.get(branch)?.extensionRunner;
                        if (!runner?.hasHandlers('tool_call') && !runner?.hasHandlers('tool_result')) {
                            for (const mapping of command.outcome.reuse_tool_result ?? []) {
                                try {
                                    const reuse = prepareReusedToolResult(branch, branch, mapping, command.command_id);
                                    if (reuse.source || reuse.packed !== undefined) {
                                        reusedToolResults.set(key(branch, mapping.target_action_id), reuse);
                                    }
                                } catch {
                                    // Pi may have evicted the source independently. Run the original call.
                                }
                            }
                        }
                    } finally {
                        gate.release(branch, 'result_arbitration', command.operation_id);
                    }
                }
            }
            return;
        }
        case 'prepare_acceptance': {
            const parent = command.authority_branch_id;
            if (parent === branch || [parent, branch].some(id => cancelled.has(id) || !sessions.has(id))) {
                throw Error('Acceptance sessions unavailable');
            }
            if (command.reuse_tool_result) {
                const hasToolHooks = [parent, branch].some(id => {
                    const runner = sessions.get(id).extensionRunner;
                    return runner?.hasHandlers('tool_call') || runner?.hasHandlers('tool_result');
                });
                if (hasToolHooks) throw Error('Tool result reuse requires unmodified tool calls and results');
                for (const mapping of command.reuse_tool_result) reusedToolResult(branch, parent, mapping);
            }
            if (!command.target_suspended) {
                if ([parent, branch].some(id => gate.has(id, 'acceptance'))) throw Error('Acceptance already pending');
                for (const id of [parent, branch]) gate.block(id, 'acceptance');
                return;
            }
            if ([parent, branch].some(id => !gate.has(id, 'acceptance'))) throw Error('Acceptance pause missing');
            // A terminal partial acceptance no longer needs its in-flight inference.
            if (command.part && !command.keep_candidate) {
                if (host.hasActiveAction(branch, 'model_inference')) {
                    void sessions.get(branch)?.abort().catch(() => {});
                }
                return;
            }
            return;
        }
        case 'cancel_acceptance':
            if (branch === authority && tree.accepted?.has(branch)) {
                await access.control({command:'promote',branch_id:branch});
            }
            gate.release(branch, 'acceptance');
            return;
        case 'promote': {
            if(cancelled.has(branch)||!sessions.has(branch))throw Error('Branch unavailable');
            const parent = command.parent_branch_id;
            if (typeof parent !== 'string' || !parent) throw Error('Promotion parent missing');
            if (command.replace && (command.execution_access || command.part || parent !== authority || !gate.has(parent, 'acceptance'))) {
                throw Error('Invalid full session replacement');
            }
            if (command.part) {
                if (!sessions.has(parent) || !gate.has(parent, 'acceptance')) throw Error('Target acceptance pause missing');
                const targets = new Set<string>();
                const reused = (command.reuse_tool_result ?? []).map((mapping: ToolReuse) => {
                    const target = key(parent, mapping.target_action_id);
                    if (targets.has(target) || reusedToolResults.has(target)) throw Error('Duplicate tool reuse target');
                    targets.add(target);
                    return [target, prepareReusedToolResult(branch, parent, mapping, command.command_id)] as const;
                });
                for (const [id, reuse] of reused) reusedToolResults.set(id, reuse);
                appendPartialResults(parent, {...command, notification:undefined}, branch);
                if (command.notification) {
                    try {
                        await notifications.accept(sessions.get(parent), command, () => appendPartialResults(parent, {
                            command_id:command.command_id, notification:command.notification,
                        }));
                    } catch (error) {
                        await report({message:'adapter_capability_gap',branch_id:parent,capability:'notification',status:'failed',reason:`${command.command_id}: ${error}`});
                    }
                }
                return;
            }
            if (command.execution_access) {
                if (!gate.has(branch, 'acceptance') || !gate.has(parent, 'acceptance')) throw Error('Full acceptance pause missing');
                if (ascProxy.environmentId(parent) !== command.execution_access.environment_id) throw Error('Full acceptance target mismatch');
            }
            const replacesAuthority = parent === authority;
            tree.accept(branch, parent, replacesAuthority, command.replace);
            if (command.replace || command.execution_access) ascProxy.unbind(parent);
            if (command.execution_access) {
                ascProxy.bind(branch, command.execution_access);
                const inputs = acceptanceInputs.get(parent);
                if (inputs?.length) acceptanceInputs.set(branch, [...inputs, ...(acceptanceInputs.get(branch) ?? [])]);
                acceptanceInputs.delete(parent);
            }
            if (replacesAuthority) {
                authority = branch;
                if (!command.replace) replacePredictedResults(branch, sessions.get(branch).messages);
                const fork = modelForks.get(branch);
                if (fork) {
                    modelForks.delete(branch);
                    const authoritySession = sessions.get(parent);
                    await fork.session.setModel(authoritySession?.model ?? fork.authorityModel);
                    await fork.session.setThinkingLevel(authoritySession?.thinkingLevel ?? fork.authorityThinking);
                }
            }
            await access.control({...command, parent_branch_id:parent});
            host.promote(branch, parent, replacesAuthority);
            if(command.notification!==undefined){
                try {
                    await notifications.accept(sessions.get(branch), command, () => appendPartialResults(branch, {
                        command_id:command.command_id, notification:command.notification,
                    }));
                } catch(error) {
                    // Notification persistence cannot undo an applied Promote.
                    console.error(`Notification persistence failed for ${command.command_id}:`,error);
                    await report({message:'adapter_capability_gap',branch_id:branch,capability:'notification',status:'failed',reason:`${command.command_id}: ${error}`});
                }
            }
            return;
        }
        case 'ui_prompt_answer':
            interaction.answer(branch,command.prompt_id,command.answer,command.cancelled,command.reason);return;
        case 'get_commands': {
            if(commandCatalog !== undefined) await report({message:'commands_listed',branch_id:authority,request_id:command.request_id,commands:commandCatalog});
            return;
        }
        case 'abort':
            interaction.cancel(branch);
            abortContinuation(branch);
            aborting.add(branch);
            try { const stopped=sessions.get(branch)?.abort();actions.cancel(branch);gate.clear(branch, 'result_arbitration');await ascProxy.cancel(branch);await stopped;await finishActions(branch,'cancelled');syncTranscript(branch);await completeTurn(branch); }
            finally { aborting.delete(branch); }
            return;
        case 'discard': {
            yieldCandidates.delete(branch);
            modelForks.delete(branch);
            interaction.cancel(branch);cancelled.add(branch);abortContinuation(branch);
            await sessions.get(branch)?.abort();await finishActions(branch,'cancelled');return;
        }
        case 'cleanup':
            yieldCandidates.delete(branch);
            modelForks.delete(branch);
            interaction.cancel(branch);
            cancelled.add(branch);abortContinuation(branch);
            await host.waitForSetup(branch);
            await stopSession(branch);
            await finishActions(branch,'cancelled');
            await report({message:'agent_session_released',branch_id:branch});
            await report({message:'branch_released',branch_id:branch});return;
        default:throw Error(`Unknown command ${command.command}`);
    }
}
function resolvePolicyModel(provider: string, modelId: string) {
    const registered = modelRuntime.getModel(provider, modelId);
    if (registered !== undefined) return registered;
    const resolved = resolveCliModel({ cliModel: `${provider}/${modelId}`, cliThinking: thinkingLevel, modelRuntime });
    if (resolved.error || resolved.model?.provider !== provider || resolved.model.id !== modelId) return;
    // Pi can synthesize an exact ID for any unknown model. Only reuse it if Pi is already configured to run it.
    if (resolved.warning) return model?.provider === provider && model.id === modelId ? model : undefined;
    return resolved.model;
}
const driver: ProductDriver = {
    async models(required) {
        return required.filter(id => {
            const slash = id.indexOf('/');
            return slash > 0 && resolvePolicyModel(id.slice(0, slash), id.slice(slash + 1)) !== undefined;
        });
    },
    async replayEffect(branch, operation, name, args, signal) {
        const tool = sessions.get(branch)?.agent.state.tools.find(tool => tool.name === name);
        if (!tool || filesystemToolSelection.tools.includes(name)) throw Error('Replay requires a real host tool');
        signal.throwIfAborted();
        const execute = realToolExecutors.get(tool) ?? tool.execute.bind(tool);
        const result = await execute(operation, args, signal);
        signal.throwIfAborted();
        if (result?.isError) throw Error('Host tool reported a replay error');
    },
    async completeModel(request, signal) {
        const model = resolvePolicyModel(request.provider, request.model);
        if (!model) throw Error('Policy model unavailable');
        const result = await modelRuntime.complete(model,
            {messages: [{role: 'user', content: request.prompt, timestamp: Date.now()}]},
            {signal, maxTokens: request.max_tokens, maxRetries: 0});
        recordPolicyModelUsage(result.usage);
        const text = (result.stopReason === 'stop' || result.stopReason === 'length')
            ? result.content.filter(part => part.type === 'text').map(part => part.text).join('')
            : null;
        return { text, usage: result.usage };
    },
    capabilities,
    handle,
    sessionReference() {
        const {id, cwd} = tree.manager.getHeader();
        return {file: tree.manager.getSessionFile(), id, cwd, driver: 'pi'};
    },
    cancelPending(branch) {
        interaction.cancel(branch);
        if (branch === undefined) {
            abortContinuation();
        }
    },
    abortSessions: () => Promise.allSettled([...sessions.values()].map(session => session.abort())),
    branches: () => tree.branches.keys(),
    closeBranch: stopSession,
    close: () => tree.settle(),
};

process.exit(await host.run(driver));
