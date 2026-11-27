export type GateReason = 'recovery_pause' | 'rebalanced' | 'acceptance' | 'extent_reached'
    | 'effect_gate' | 'environment_binding' | 'result_arbitration';

type Block = [reason: GateReason, operation?: string, scope?: 'model' | 'tool'];
type Scope = 'model' | 'tool';

export class BranchGate {
    private blocks = new Map<string | null, Map<string, Block>>();
    private listeners = new Map<string, Set<() => void>>();

    block(branch: string | null, reason: GateReason, operation?: string, scope?: Scope) {
        const blocks = this.blocks.get(branch) ?? new Map<string, Block>();
        const key = JSON.stringify([reason, operation]);
        if (blocks.has(key)) return false;
        blocks.set(key, [reason, operation, scope]);
        this.blocks.set(branch, blocks);
        return true;
    }

    has(branch: string | null, reason: GateReason, operation?: string) {
        return this.blocks.get(branch)?.has(JSON.stringify([reason, operation])) ?? false;
    }

    release(branch: string | null, reason: GateReason, operation?: string) {
        const blocks = this.blocks.get(branch);
        if (!blocks?.delete(JSON.stringify([reason, operation]))) return false;
        if (!blocks.size) this.blocks.delete(branch);
        this.notify(branch);
        return true;
    }

    clear(branch: string, reason?: GateReason) {
        if (reason === undefined) {
            if (this.blocks.delete(branch)) this.notify(branch);
        } else {
            for (const [current, operation] of this.blocks.get(branch)?.values() ?? []) {
                if (current === reason) this.release(branch, current, operation);
            }
        }
    }

    private notify(branch: string | null) {
        const groups = branch === null ? this.listeners.values() : [this.listeners.get(branch)];
        for (const group of groups) for (const check of group ?? []) check();
    }

    async waitUntilClear(branch: string, signal?: AbortSignal, scope?: Scope, ignore: readonly GateReason[] = []) {
        const blocked = () => {
            for (const owner of [null, branch]) {
                for (const [reason, , target] of this.blocks.get(owner)?.values() ?? []) {
                    if ((!scope || !target || scope === target) && !ignore.includes(reason)) return true;
                }
            }
            return false;
        };
        while (true) {
            signal?.throwIfAborted();
            if (!blocked()) return;
            await new Promise<void>((resolve, reject) => {
                const listeners = this.listeners.get(branch) ?? new Set<() => void>();
                const cleanup = () => {
                    listeners.delete(check);
                    if (!listeners.size) this.listeners.delete(branch);
                    signal?.removeEventListener('abort', abort);
                };
                const abort = () => { cleanup(); reject(signal?.reason); };
                const check = () => { if (!blocked()) { cleanup(); resolve(); } };
                listeners.add(check);
                this.listeners.set(branch, listeners);
                signal?.addEventListener('abort', abort, {once:true});
            });
        }
    }

    snapshot() {
        return [...this.blocks].map(([branch, blocks]) => [branch, [...blocks.values()]] as const);
    }

    restore(record: ReturnType<BranchGate['snapshot']>) {
        for (const [branch, blocks] of record) {
            for (const [reason, operation, scope] of blocks) this.block(branch, reason, operation, scope);
        }
    }

    releaseAll() {
        this.blocks.clear();
        this.notify(null);
    }
}

type Held = {
    kind: string;
    released: boolean;
    wake?: (error?: unknown) => void;
};

export class ActionHold {
    private actions = new Map<string, Map<string, Held>>();

    find(branch: string, kind: string) {
        for (const [id, held] of this.actions.get(branch) ?? []) if (held.kind === kind) return id;
    }

    has(branch: string, id: string) { return this.actions.get(branch)?.has(id) ?? false; }

    private add(branch: string, id: string, kind: string, released = false) {
        const actions = this.actions.get(branch) ?? new Map<string, Held>();
        const held = {kind, released};
        actions.set(id, held);
        this.actions.set(branch, actions);
        return held;
    }

    async wait(branch: string, id: string, kind: string, signal: AbortSignal | undefined, request?: () => Promise<void>) {
        signal?.throwIfAborted();
        const previous = this.actions.get(branch)?.get(id);
        const held: Held = previous ?? this.add(branch, id, kind);
        if (held.wake) throw Error('Action already waiting for admission');
        try {
            if (!held.released) {
                await new Promise<void>((resolve, reject) => {
                    const finish = (error?: unknown) => {
                        signal?.removeEventListener('abort', abort);
                        held.wake = undefined;
                        if (error === undefined) resolve(); else reject(error);
                    };
                    const abort = () => finish(signal?.reason);
                    held.wake = finish;
                    signal?.addEventListener('abort', abort, {once:true});
                    if (!previous && request) void request().catch(finish);
                });
            }
        } catch (error) {
            this.remove(branch, id);
            throw error;
        }
    }

    remove(branch: string, id: string) {
        const actions = this.actions.get(branch);
        if (actions?.delete(id) && !actions.size) this.actions.delete(branch);
    }

    release(branch: string, id: string) {
        const held = this.actions.get(branch)?.get(id);
        if (!held) return false;
        held.released = true;
        held.wake?.();
        return true;
    }

    cancel(branch: string, error = Error('Action admission cancelled')) {
        const actions = this.actions.get(branch);
        this.actions.delete(branch);
        for (const held of actions?.values() ?? []) held.wake?.(error);
    }

    snapshot() {
        return [...this.actions].flatMap(([branch, actions]) => [...actions].map(
            ([id, {kind, released}]) => [branch, id, kind, released] as const));
    }

    restore(record: ReturnType<ActionHold['snapshot']>) {
        for (const [branch, id, kind, released] of record) this.add(branch, id, kind, released);
    }

    cancelAll() {
        for (const branch of this.actions.keys()) this.cancel(branch);
    }
}
