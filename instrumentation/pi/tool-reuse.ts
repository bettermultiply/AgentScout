import type { ToolResultMessage } from '../../../pi/packages/ai/src/types.ts';
import type { ActionHold } from '../core/waits.ts';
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

export function prepareReusedToolResult(branch: string, parent: string, mapping: ToolReuse, commandId: string, boundary: {
    actions: Pick<ActionHold, 'has'>;
    toolNames: ReadonlyMap<string, string> | undefined;
    checkpointTarget: {type: string; name: string} | undefined;
    arbitrating: boolean;
    result: (branch: string, action: string) => ToolResultMessage | undefined;
}) {
    const {target_action_id, output_position} = mapping;
    const held = boundary.actions.has(parent, target_action_id);
    const name = held ? boundary.toolNames?.get(target_action_id) : undefined;
    const target = boundary.checkpointTarget ?? (name !== undefined ? {type: 'toolCall', name} : undefined);
    if ((!boundary.arbitrating && !held) || !target
        || (output_position === 'pipe' && (target.type !== 'toolCall' || target.name !== 'bash'))) {
        throw Error('Accepted tool result pairing unavailable');
    }
    const ids = reuseSourceIds(branch, mapping);
    const sources = ids.map(id => {
        const result = boundary.result(id.branch_id, id.action_id);
        if (!result || (output_position === 'before' && result.isError)) {
            throw Error('Accepted tool result pairing unavailable');
        }
        return {...id, result};
    });
    const origin = {command_id:commandId, sources:ids};
    if (mapping.derived_output !== undefined) {
        const derived = typeof mapping.derived_output === 'string'
            ? {text: mapping.derived_output, isError: false, exitCode: undefined}
            : {text: mapping.derived_output.text, isError: mapping.derived_output.is_error ?? false, exitCode: mapping.derived_output.exit_code};
        return {source: {role:'toolResult' as const, toolCallId:target_action_id, toolName:target.name,
            timestamp:Date.now(), content:[{type:'text' as const, text:derived.text}], isError:derived.isError,
            ...(derived.exitCode === undefined ? {} : {details:{exitCode:derived.exitCode}})},
            remainder: undefined, origin};
    }
    const remainder = mapping.arguments ? mapping : undefined;
    if (!mapping.arguments && ids.length === 1) {
        return {source: {...structuredClone(sources[0].result), toolCallId: target_action_id}, remainder, origin};
    }
    // Snapshot into the Authority cache before acknowledging Promote: donors can now be released.
    const packed = packReuseSources(sources);
    const {timestamp} = sources[0].result;
    const source: ToolResultMessage | undefined = packed === undefined ? undefined : {
        role:'toolResult', toolCallId:target_action_id, toolName:target.name, timestamp,
        content:[{type:'text', text:packed}], isError:sources.some(item => item.result.isError),
    };
    return {source, packed, remainder, origin};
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
