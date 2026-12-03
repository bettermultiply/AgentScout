import { randomUUID } from 'node:crypto';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, posix } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { Context } from '@deepseek-ai/cordis';
import type {} from '@deepseek-ai/dsh-agent';
import type { AscProxy } from '../core/asc-proxy.ts';
import type { dshModules } from './installation.ts';

type Branch = { id: string; cwd: string };
const branches = new Map<string, Branch>();
let proxy: Pick<AscProxy, 'operation'>;
let taskId: string;
export let modules: ReturnType<typeof dshModules>;

export function registerBranch(sessionId: string, branch: Branch) {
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

export function operation(branch: Branch, name: string, args: unknown, signal?: AbortSignal,
    output?: (value: { stream: 'stdout' | 'stderr'; bytes: Buffer }) => void) {
    return proxy.operation(branch.id, randomUUID(), name, args, { task_id: taskId }, signal, output);
}

export function executionProfile(runtime: Pick<AscProxy, 'operation'>, task: string, installation: ReturnType<typeof dshModules>) {
    proxy = runtime;
    taskId = task;
    modules = installation;
    const directory = mkdtempSync(join(tmpdir(), 'ascout-dsh-'));
    const path = join(directory, 'execution.patch.yml');
    const providers = ['fs', 'subprocess', 'sandbox'];
    const patch = [
        ...['fs-sandbox', 'subprocess', 'sandbox'].map(id => ({ id, disabled: true })),
        { insert: providers.map(name => ({ id: `ascout-${name}`, name: fileURLToPath(new URL(`./${name}.ts`, import.meta.url)) })) },
    ];
    try {
        writeFileSync(path, JSON.stringify(patch));
    } catch (error) {
        rmSync(directory, { recursive: true, force: true });
        throw error;
    }
    // dsh watches its overlays for the lifetime of the profile.
    return { path, dispose: () => rmSync(directory, { recursive: true, force: true }) };
}
