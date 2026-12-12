export type ActionWrites = { paths: string[]; truncated: boolean };
export type ActionReads = { paths: string[]; truncated: boolean };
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

export type SplitSegment = {
    op?: string | null;
    command: string;
};

export type BashSplit = {
    segments: SplitSegment[];
};

export const WRITE_OPERATIONS = new Set(['exec', 'write_file', 'replace_text', 'delete_file', 'move_file']);
export const READ_OPERATIONS = new Set(['exec', 'read_file', 'list_directory', 'stat_path', 'resolve_path']);

export function validateSplitSegments(segments: readonly SplitSegment[]): void {
    if (!Array.isArray(segments) || segments.length < 2) {
        throw Error('Invalid split_execute segments');
    }
    for (let i = 0; i < segments.length; i++) {
        const seg = segments[i];
        if (!seg || typeof seg.command !== 'string' || !seg.command.trim()) {
            throw Error('Invalid split_execute segment command');
        }
        if (i === 0) {
            if (seg.op != null) throw Error('Invalid split_execute first segment op');
        } else if (!seg.op || !['&&', '||', ';', '\n'].includes(seg.op)) {
            throw Error('Invalid split_execute segment op');
        }
    }
}

export function hasErrexit(statePreamble: string): boolean {
    return /(?:^|\n)set -o errexit(?:\n|$)/.test(statePreamble);
}

export function shouldSkipSegment(
    op: string | null | undefined,
    exitCode: number | undefined,
    statePreamble = '',
    isError = false,
    timedOut = false,
    aborted = false,
): 'run' | 'skip' | 'stop' {
    if (timedOut || aborted) return 'stop';
    const rc = exitCode ?? (isError ? 1 : 0);
    if (op === '&&') return rc === 0 ? 'run' : 'skip';
    if (op === '||') return rc !== 0 ? 'run' : 'skip';
    if (rc !== 0 && hasErrexit(statePreamble)) return 'stop';
    return 'run';
}

export function spliceSplitSegments(
    queue: readonly SplitSegment[],
    index: number,
    subSegments: readonly SplitSegment[],
): SplitSegment[] {
    validateSplitSegments(subSegments);
    const inheritedOp = queue[index]?.op ?? null;
    const expanded: SplitSegment[] = subSegments.map((seg, i) =>
        i === 0 ? { op: inheritedOp, command: seg.command } : { op: seg.op ?? null, command: seg.command },
    );
    return [...queue.slice(0, index), ...expanded, ...queue.slice(index + 1)];
}

const READONLY_SHELL_VARS = new Set([
    '__ascout_fd',
    'BASH_EXECUTION_STRING',
    'PWD',
    'OLDPWD',
    'SHLVL',
    '_',
    'PIPESTATUS',
    'FUNCNAME',
    'BASH_LINENO',
    'BASH_SOURCE',
    'BASH_ARGC',
    'BASH_ARGV',
    'LINENO',
    'RANDOM',
    'SRANDOM',
    'SECONDS',
    'EPOCHSECONDS',
    'EPOCHREALTIME',
]);

function shellQuote(value: string): string {
    return `'${value.replace(/'/g, `'"'"'`)}'`;
}

export function wrapBashPrefixWithStateCapture(command: string, token: string): string {
    return [
        'exec {__ascout_fd}>&1',
        '__ascout_capture_state() {',
        '  local __rc=$?',
        '  local __opts',
        '  __opts=$(set +o 2>/dev/null || true)',
        '  set +e',
        '  {',
        `    printf '\n__ASCOUT_%s_${token}__\n' 'STATE'`,
        '    pwd -P',
        `    printf '\n__ASCOUT_%s_${token}__\n' 'ENV'`,
        '    declare -p 2>/dev/null || true',
        `    printf '\n__ASCOUT_%s_${token}__\n' 'FUNCS'`,
        '    declare -fp 2>/dev/null || true',
        `    printf '\n__ASCOUT_%s_${token}__\n' 'OPTS'`,
        '    printf "%s\n" "$__opts"',
        '    shopt -p 2>/dev/null || true',
        `    printf '\n__ASCOUT_%s_${token}__\n' 'END'`,
        '  } >&"$__ascout_fd" 2>/dev/null',
        '  eval "exec ${__ascout_fd}>&-" 2>/dev/null || true',
        '  return "$__rc"',
        '}',
        'trap __ascout_capture_state EXIT',
        command,
    ].join('\n');
}

export function parseBashCapturedState(output: string, token: string): { output: string; statePreamble: string } {
    const startMarker = `__ASCOUT_STATE_${token}__`;
    const envMarker = `__ASCOUT_ENV_${token}__`;
    const funcsMarker = `__ASCOUT_FUNCS_${token}__`;
    const optsMarker = `__ASCOUT_OPTS_${token}__`;
    const endMarker = `__ASCOUT_END_${token}__`;
    const startIndex = output.indexOf(startMarker);
    const endIndex = startIndex >= 0 ? output.indexOf(endMarker, startIndex) : -1;
    if (startIndex < 0 || endIndex < 0) {
        return { output, statePreamble: '' };
    }
    const blockStart = startIndex > 0 && output[startIndex - 1] === '\n' ? startIndex - 1 : startIndex;
    const afterEnd = endIndex + endMarker.length;
    const blockEnd = output[afterEnd] === '\n' ? afterEnd + 1 : afterEnd;
    const cleanOutput = output.slice(0, blockStart) + output.slice(blockEnd);
    const payload = output.slice(startIndex + startMarker.length, endIndex);

    const envIdx = payload.indexOf(envMarker);
    const funcsIdx = payload.indexOf(funcsMarker);
    const optsIdx = payload.indexOf(optsMarker);
    if (envIdx < 0 || funcsIdx < 0 || optsIdx < 0) {
        return { output: cleanOutput, statePreamble: '' };
    }

    const cwd = payload.slice(0, envIdx).trim();
    const envBlock = payload.slice(envIdx + envMarker.length, funcsIdx).trim();
    const funcsBlock = payload.slice(funcsIdx + funcsMarker.length, optsIdx).trim();
    const optsBlock = payload.slice(optsIdx + optsMarker.length).trim();

    const lines: string[] = [];
    if (cwd) {
        lines.push(`cd -- ${shellQuote(cwd)}`);
    }
    if (envBlock) {
        for (const record of envBlock.split(/^(?=declare -)/m)) {
            const match = /^declare -([a-zA-Z-]+) ([A-Za-z_][A-Za-z0-9_]*)(?:=|\s|$)/.exec(record);
            if (!match) continue;
            const [, flags, name] = match;
            if (flags.includes('r') || READONLY_SHELL_VARS.has(name)) continue;
            lines.push(record.trimEnd());
        }
    }
    if (funcsBlock) {
        lines.push(funcsBlock);
        lines.push('unset -f __ascout_capture_state 2>/dev/null || true');
    }
    const deferredErrexit: string[] = [];
    if (optsBlock) {
        for (const optLine of optsBlock.split('\n')) {
            const trimmed = optLine.trim();
            if (!trimmed) continue;
            if (trimmed === 'set -o errexit') {
                deferredErrexit.push(trimmed);
            } else {
                lines.push(`${trimmed} 2>/dev/null || true`);
            }
        }
    }
    lines.push(...deferredErrexit);
    return { output: cleanOutput, statePreamble: lines.join('\n') };
}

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
            }
            if (watchReads) {
                const prior = evidence.action_reads;
                evidence.action_reads = {
                    paths: [...new Set([...(prior?.paths ?? []), ...(reads?.paths ?? [])])].sort(),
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
            if (writesPostFork) {
                const prior = evidence.action_writes_post_fork;
                evidence.action_writes_post_fork = {
                    paths: [...new Set([...(prior?.paths ?? []), ...(writesPostFork.paths ?? [])])].sort(),
                    truncated: Boolean(prior?.truncated || writesPostFork.truncated !== false),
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
    hasRemainingSegments: boolean;
    pendingSiblings: readonly TCall[];
    runRemainingSegments?: () => Promise<TResult>;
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
    if (plan.hasRemainingSegments) {
        if (!plan.runRemainingSegments) throw Error('Missing runRemainingSegments for split turn continuation');
        const targetResult = await plan.runRemainingSegments();
        if (plan.signal?.aborted) return;
        await plan.recordResult(plan.targetCall, targetResult);
    } else if (plan.predictedResult) {
        await plan.recordResult(plan.targetCall, plan.predictedResult());
    }
    for (const sibling of plan.pendingSiblings) {
        if (plan.signal?.aborted) return;
        const siblingResult = await plan.runSiblingCall(sibling);
        if (plan.signal?.aborted) return;
        await plan.recordResult(sibling, siblingResult);
    }
}
