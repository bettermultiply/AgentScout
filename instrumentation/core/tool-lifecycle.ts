export type ActionWrites = { paths: string[]; truncated: boolean };
export type ActionReads = { paths: string[]; dir_listings?: string[]; truncated: boolean };
export type ActionNetAccesses = { accesses: unknown[]; truncated: boolean };

export type ToolEvidence = {
    action_writes?: ActionWrites;
    action_writes_post_fork?: ActionWrites;
    action_reads?: ActionReads;
    action_net_accesses?: ActionNetAccesses;
    reused_tool_result?: boolean;
    simulated?: boolean;
    adapter_id?: string;
    op_id?: string;
    [field: string]: unknown;
};

export type ToolExecutionRecord = {
    result?: unknown;
    evidence?: ToolEvidence;
};

export type ToolReuseMapping = {
    source_action_id: string;
    target_action_id: string;
    model_action_id?: string;
    arguments?: unknown;
    output_position?: 'before' | 'after';
};

export const WRITE_OPERATIONS = new Set(['exec', 'write_file', 'replace_text', 'delete_file', 'move_file']);
export const READ_OPERATIONS = new Set(['exec', 'read_file', 'list_directory', 'stat_path', 'resolve_path']);

export function mergeReusedContent<T extends { type: string; text?: string }>(
    sourceContent: readonly T[],
    remainderContent: readonly T[],
    outputPosition: 'before' | 'after' | undefined,
): T[] {
    const before = outputPosition === 'before';
    const parts = before ? [...sourceContent, ...remainderContent] : [...remainderContent, ...sourceContent];
    const content: T[] = [];
    for (const part of parts) {
        const previous = content.at(-1);
        if (part.type === 'text' && previous?.type === 'text'
            && typeof part.text === 'string' && typeof previous.text === 'string') {
            previous.text += part.text;
        } else {
            content.push({ ...part });
        }
    }
    return content;
}

export function formatToolActionResult({
    toolName,
    args,
    content,
    isError,
    details,
    runtimeResult,
}: {
    toolName: string;
    args: unknown;
    content: unknown;
    isError: boolean;
    details?: unknown;
    runtimeResult?: unknown;
}): Record<string, unknown> {
    const resultFields = runtimeResult && typeof runtimeResult === 'object' && !Array.isArray(runtimeResult)
        ? runtimeResult as Record<string, unknown>
        : {};
    const detailExitCode = details && typeof details === 'object' && !Array.isArray(details)
        && typeof (details as Record<string, unknown>).exitCode === 'number'
        ? (details as Record<string, unknown>).exitCode
        : undefined;
    return {
        payload: runtimeResult ?? null,
        ...resultFields,
        ...(resultFields.exit_code === undefined && detailExitCode !== undefined
            ? { exit_code: detailExitCode }
            : {}),
        content,
        is_error: isError,
        tool_name: toolName,
        arguments: args ?? {},
        details: details ?? null,
    };
}

export type ActionSemantic = 'read' | 'write' | 'exec' | 'other';

export function inferToolSemantics(toolName: string, args: unknown): ActionSemantic[] {
    switch (toolName) {
        case 'read':
        case 'read_file':
        case 'list_directory':
        case 'stat_path':
        case 'resolve_path':
            return ['read'];
        case 'write':
        case 'write_file':
            return ['write'];
        case 'edit':
        case 'replace_text':
            return ['read', 'write'];
        case 'bash':
        case 'exec': {
            const semantics: ActionSemantic[] = ['exec'];
            const command = args && typeof args === 'object' && !Array.isArray(args)
                ? (args as Record<string, unknown>).command
                : undefined;
            const source = typeof command === 'string' ? command : '';
            const words = source.split(/[\s;|&()]+/);
            if (source.includes('<') || words.some(w => ['cat', 'head', 'tail', 'grep', 'rg', 'ls', 'find'].includes(w))) {
                semantics.push('read');
            }
            if (source.includes('>') || words.some(w => ['touch', 'cp', 'mv', 'rm', 'mkdir', 'tee'].includes(w))) {
                semantics.push('write');
            }
            return semantics;
        }
        default:
            return ['other'];
    }
}

export function createToolEvidenceTracker() {
    const records = new Map<string, ToolExecutionRecord>();
    const id = (branch: string, actionId: string) => `${branch}:${actionId}`;

    return {
        get(branch: string, actionId: string): ToolExecutionRecord | undefined {
            return records.get(id(branch, actionId));
        },
        set(branch: string, actionId: string, record: ToolExecutionRecord): void {
            records.set(id(branch, actionId), record);
        },
        mergeEvidence(branch: string, actionId: string, patch: ToolEvidence): void {
            const key = id(branch, actionId);
            const previous = records.get(key);
            records.set(key, { ...previous, evidence: { ...previous?.evidence, ...patch } });
        },
        recordOperation(
            branch: string,
            actionId: string,
            watchWrites: boolean,
            writes?: Partial<ActionWrites>,
            accesses?: ActionNetAccesses,
            watchReads = false,
            reads?: Partial<ActionReads>,
            writesPostFork?: Partial<ActionWrites>,
        ): void {
            if (!watchWrites && !watchReads && !accesses && !writesPostFork) return;
            const key = id(branch, actionId);
            const previous = records.get(key);
            const evidence: ToolEvidence = { ...previous?.evidence };
            if (watchWrites) {
                const prior = evidence.action_writes;
                evidence.action_writes = {
                    paths: [...new Set([...(prior?.paths ?? []), ...(writes?.paths ?? [])])].sort(),
                    truncated: Boolean(prior?.truncated || writes?.truncated !== false),
                };
            } else if (watchReads && !evidence.action_writes) {
                // A read-only Runtime operation has an explicitly empty write set.
                evidence.action_writes = { paths: [], truncated: false };
            }
            if (watchReads) {
                const prior = evidence.action_reads;
                const dir_listings = [...new Set([...(prior?.dir_listings ?? []), ...(reads?.dir_listings ?? [])])].sort();
                evidence.action_reads = {
                    paths: [...new Set([...(prior?.paths ?? []), ...(reads?.paths ?? [])])].sort(),
                    ...(dir_listings.length > 0 ? { dir_listings } : {}),
                    truncated: Boolean(prior?.truncated || reads?.truncated !== false),
                };
            }
            if (accesses) {
                const prior = evidence.action_net_accesses;
                const merged = [...(prior?.accesses ?? []), ...accesses.accesses];
                evidence.action_net_accesses = {
                    accesses: [...new Map(merged.map(access => [JSON.stringify(access), access])).values()],
                    truncated: Boolean(prior?.truncated || accesses.truncated),
                };
            }
            if (writesPostFork || (watchWrites && evidence.action_writes_post_fork)) {
                const post = writesPostFork ?? writes;
                const prior = evidence.action_writes_post_fork;
                evidence.action_writes_post_fork = {
                    paths: [...new Set([...(prior?.paths ?? []), ...(post?.paths ?? [])])].sort(),
                    truncated: Boolean(prior?.truncated || post?.truncated !== false || !Array.isArray(post?.paths)),
                };
            }
            records.set(key, { ...previous, evidence });
        },
        take(branch: string, actionId: string): ToolExecutionRecord | undefined {
            const key = id(branch, actionId);
            const record = records.get(key);
            records.delete(key);
            return record;
        },
        delete(branch: string, actionId: string): void {
            records.delete(id(branch, actionId));
        },
        clearBranch(branch: string): void {
            const prefix = `${branch}:`;
            for (const key of records.keys()) {
                if (key.startsWith(prefix)) records.delete(key);
            }
        },
    };
}

export type TurnContinuationPlan<TCall, TResult> = {
    targetCall: TCall;
    pendingSiblings: readonly TCall[];
    predictedResult?: () => TResult;
    runSiblingCall: (call: TCall) => Promise<TResult>;
    recordResult: (call: TCall, result: TResult) => Promise<void> | void;
    signal?: AbortSignal;
};

export function pendingSiblingCalls<TCall>(
    calls: readonly TCall[],
    targetId: string,
    getId: (call: TCall) => string,
    completedIds: ReadonlySet<string>,
): TCall[] {
    return calls.filter(call => {
        const id = getId(call);
        return id !== targetId && !completedIds.has(id);
    });
}

export async function runTurnContinuation<TCall, TResult>(
    plan: TurnContinuationPlan<TCall, TResult>,
): Promise<void> {
    if (plan.signal?.aborted) return;
    if (plan.predictedResult) {
        await plan.recordResult(plan.targetCall, plan.predictedResult());
    }
    for (const sibling of plan.pendingSiblings) {
        if (plan.signal?.aborted) return;
        const siblingResult = await plan.runSiblingCall(sibling);
        if (plan.signal?.aborted) return;
        await plan.recordResult(sibling, siblingResult);
    }
}
