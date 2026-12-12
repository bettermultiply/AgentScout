import { AsyncLocalStorage } from 'node:async_hooks';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, posix } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { Context } from '@deepseek-ai/cordis';
import type {} from '@deepseek-ai/dsh-agent';
import { READ_OPERATIONS, WRITE_OPERATIONS, createToolEvidenceTracker, type ActionNetAccesses, type ActionReads, type ActionWrites } from '../core/tool-lifecycle.ts';
import type { AscProxy } from '../core/asc-proxy.ts';
import type { BranchGate, GateReason } from '../core/waits.ts';
import type { dshModules } from './installation.ts';

type Branch = { id: string; cwd: string };
const branches = new Map<string, Branch>();
let proxy: Pick<AscProxy, 'operation'>;
let toolContext: <T>(branch: string, action: string, operation: () => T) => T;
let gate: Pick<BranchGate, 'has' | 'waitUntilClear'> | undefined;
const NON_ACCEPTANCE_GATES: readonly GateReason[] = [
    'rebalanced', 'extent_reached', 'effect_gate', 'effect_write_held', 'result_arbitration',
];
const actionScope = new AsyncLocalStorage<{ branch: string; action: string; forkTrigger?: unknown }>();

export const executionEvidence = createToolEvidenceTracker();

export function withAction<T>(branch: string, action: string, operation: () => Promise<T>, forkTrigger?: unknown): Promise<T> {
    return actionScope.run({ branch, action, forkTrigger }, operation);
}
let taskId: string;
export let modules: ReturnType<typeof dshModules>;

export function registerBranch(sessionId: string, branch: Branch) {
    if (branches.has(sessionId)) throw Error('dsh session already registered');
    branches.set(sessionId, branch);
    return () => branches.delete(sessionId);
}

export function currentBranch(ctx: Context): Branch {
    const initiator = ctx.get('agents')?.currentInitiator();
    const branch = initiator ? branches.get(initiator.session.id)
        : branches.size === 1 ? branches.values().next().value : undefined;
    if (!branch) throw Error('No AScout branch owns this execution request');
    return branch;
}

export function runtimePath(branch: Branch, path: string) {
    if (!posix.isAbsolute(path)) return path;
    const relative = posix.relative(branch.cwd, path);
    return relative === '' || (relative !== '..' && !relative.startsWith('../')) ? relative || '.' : path;
}

export async function operation(branch: Branch, name: string, args: unknown, signal?: AbortSignal,
    output?: (value: { stream: 'stdout' | 'stderr'; bytes: Buffer }) => void,
    recordSubcommands = false) {
    const scope = actionScope.getStore();
    if (scope?.branch !== branch.id && gate?.has(branch.id, 'acceptance')) {
        await gate.waitUntilClear(branch.id, signal, undefined, NON_ACCEPTANCE_GATES);
    }
    let execArgs = args;
    if (name === 'exec' && scope?.branch === branch.id && scope.forkTrigger !== undefined) {
        const trigger = scope.forkTrigger;
        scope.forkTrigger = undefined;
        execArgs = { ...((args ?? {}) as Record<string, unknown>), fork_trigger: trigger };
    }
    const run = () => proxy.operation(branch.id, randomUUID(), name, execArgs, {
        task_id: taskId, ...(scope?.branch === branch.id ? { tool_call_id: scope.action } : {}),
    }, signal, output);
    const execute = () => scope?.branch === branch.id ? toolContext(branch.id, scope.action, run) : run();
    const watchWrites = process.env.ASCOUT_ACTION_WRITES === '1' && WRITE_OPERATIONS.has(name);
    const watchReads = process.env.ASCOUT_ACTION_READS === '1' && READ_OPERATIONS.has(name);
    if (scope?.branch !== branch.id || (!watchWrites && !watchReads && name !== 'exec')) return execute();
    let writes: Partial<ActionWrites> | undefined;
    let writesPostFork: Partial<ActionWrites> | undefined;
    let reads: Partial<ActionReads> | undefined;
    let accesses: ActionNetAccesses | undefined;
    try {
        const result = await execute() as {
            action_writes?: Partial<ActionWrites>;
            action_writes_post_fork?: Partial<ActionWrites>;
            action_reads?: Partial<ActionReads>;
            action_net_accesses?: ActionNetAccesses;
            subcommands?: unknown[];
            subcommands_truncated?: boolean;
        } | undefined;
        writes = result?.action_writes;
        writesPostFork = result?.action_writes_post_fork;
        reads = result?.action_reads;
        accesses = result?.action_net_accesses;
        if (recordSubcommands && (result?.subcommands !== undefined || result?.subcommands_truncated)) {
            const previous = executionEvidence.get(branch.id, scope.action);
            const priorResult = previous?.result && typeof previous.result === 'object' && !Array.isArray(previous.result)
                ? previous.result as Record<string, unknown>
                : {};
            executionEvidence.set(branch.id, scope.action, {
                ...previous,
                result: {
                    ...priorResult,
                    ...(result.subcommands !== undefined ? { subcommands: result.subcommands } : {}),
                    ...(result.subcommands_truncated ? { subcommands_truncated: true } : {}),
                },
            });
        }
        return result;
    } catch (error) {
        accesses = (error as { action_net_accesses?: ActionNetAccesses } | undefined)?.action_net_accesses;
        throw error;
    } finally {
        executionEvidence.recordOperation(branch.id, scope.action, watchWrites, writes, accesses, watchReads, reads, writesPostFork);
    }
}

export function executionProfile(runtime: Pick<AscProxy, 'operation'>, task: string, installation: ReturnType<typeof dshModules>,
    context: typeof toolContext, branchGate?: Pick<BranchGate, 'has' | 'waitUntilClear'>) {
    proxy = runtime;
    toolContext = context;
    gate = branchGate;
    taskId = task;
    modules = installation;
    const providers = ['fs', 'subprocess', 'sandbox'];
    const patch = [
        ...['fs-sandbox', 'subprocess', 'sandbox'].map(id => ({ id, disabled: true })),
        { insert: [
            ...providers.map(name => ({ id: `ascout-${name}`, name: fileURLToPath(new URL(`./${name}.ts`, import.meta.url)) })),
            { id: 'tool-ask-user', name: installation.resolve('@deepseek-ai/dsh-tool-ask-user'), config: { mode: 'legacy' } },
        ] },
    ];
    const directory = mkdtempSync(join(tmpdir(), 'ascout-dsh-'));
    const path = join(directory, 'execution.patch.yml');
    try {
        writeFileSync(path, JSON.stringify(patch));
    } catch (error) {
        rmSync(directory, { recursive: true, force: true });
        throw error;
    }
    // dsh watches its overlays for the lifetime of the profile.
    return { path, dispose: () => rmSync(directory, { recursive: true, force: true }) };
}
