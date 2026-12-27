import type { ToolResultMessage } from '../../../pi/packages/ai/src/types.ts';

export class RetainedToolResults {
    private entries = new Map<string, {result: ToolResultMessage; bytes: number}>();
    private bytes = 0;

    get size() { return this.entries.size; }
    get(key: string) { return this.entries.get(key)?.result; }

    hasTool(name: string) {
        return [...this.entries.values()].some(entry => entry.result.toolName === name);
    }

    set(key: string, result: ToolResultMessage) {
        const bytes = Buffer.byteLength(JSON.stringify(result));
        const previous = this.entries.get(key);
        if (previous) {
            this.bytes -= previous.bytes;
            this.entries.delete(key);
        }
        if (bytes > 64 * 1024 * 1024) return;
        this.entries.set(key, {result, bytes});
        this.bytes += bytes;
        for (const [old, entry] of this.entries) {
            if (this.size <= 64 && this.bytes <= 64 * 1024 * 1024) break;
            this.entries.delete(old);
            this.bytes -= entry.bytes;
        }
    }
}
