import type { ToolResultMessage } from '../../../pi/packages/ai/src/types.ts';
import { reusedToolText } from '../core/tool-lifecycle.ts';

export type ToolReuseSource = {branch_id?: string; action_id: string};
export type ToolReuse = {
    sources: ToolReuseSource[];
    target_action_id: string;
    model_action_id?: string;
    arguments?: Record<string, unknown>;
    output_position?: 'before' | 'after' | 'pipe';
    derived_output?: string | {text: string; is_error?: boolean; exit_code?: number};
};

export function reuseTarget(
    mapping: ToolReuse,
    checkpointTarget: {type: string; name: string} | undefined,
    pendingTool: string | undefined,
    pendingToolName: string | undefined,
    arbitrating: boolean,
) {
    const {target_action_id, output_position} = mapping;
    const target = checkpointTarget ?? (pendingTool === target_action_id && pendingToolName !== undefined
        ? {type: 'toolCall', name: pendingToolName}
        : undefined);
    if ((!arbitrating && pendingTool !== target_action_id) || !target
        || (output_position === 'pipe' && (target.type !== 'toolCall' || target.name !== 'bash'))) {
        throw Error('Accepted tool result pairing unavailable');
    }
    return target;
}

export function reuseSourceIds(branch: string, mapping: ToolReuse): Required<ToolReuseSource>[] {
    const sources = mapping.sources;
    const seen = new Set<string>();
    if (!sources.length) throw Error('Invalid tool reuse sources');
    return sources.map(source => {
        const branch_id = source.branch_id ?? branch;
        const action_id = source.action_id;
        const key = JSON.stringify([branch_id, action_id]);
        if (!branch_id?.trim() || !action_id?.trim() || seen.has(key)) throw Error('Invalid tool reuse source');
        seen.add(key);
        return {branch_id, action_id};
    });
}

export function packReuseSources(sources: readonly (Required<ToolReuseSource> & {result: ToolResultMessage})[], limit = 32 * 1024 * 1024): string | undefined {
    const prefix = '{"sources":[', suffix = ']}';
    const entries: string[] = [];
    let size = prefix.length + suffix.length;
    for (const {branch_id, action_id, result} of sources) {
        const exit_code = (result.details as {exitCode?: number} | undefined)?.exitCode ?? null;
        const output = reusedToolText(result.content);
        const footer = `\n\nCommand exited with code ${exit_code}`;
        const text = result.isError && exit_code !== null && output.endsWith(footer) ? output.slice(0, -footer.length) : output;
        if (size + Buffer.byteLength(text) > limit) return undefined;
        const entryValue = {branch_id, action_id, exit_code, is_error: result.isError, text};
        const entry = JSON.stringify(entryValue);
        size += Buffer.byteLength(entry) + Number(entries.length > 0);
        if (size > limit) return undefined;
        entries.push(entry);
    }
    return size > limit ? undefined : prefix + entries.join(',') + suffix;
}
