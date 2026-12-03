import { posix } from 'node:path';
import { pathToFileURL } from 'node:url';
import type { Context } from '@deepseek-ai/cordis';
import type { FsDirEntry, FsErrorCode, FsInfo, FsMoveOutcome, FsPathInfo, FsTarget, FsVersion, FsWriteIntent } from '@deepseek-ai/dsh-fs';
import { ExecutionError } from '../core/asc-proxy.ts';
import { currentBranch, modules, operation, runtimePath } from './execution.ts';

const [{ FileSystem, FsError, FsTargetKey }, { applyHunks }] = await Promise.all([
    modules.load('@deepseek-ai/dsh-fs', '@deepseek-ai/dsh-tool-fs') as Promise<typeof import('@deepseek-ai/dsh-fs')>,
    modules.load('@deepseek-ai/dsh-fs-patch', '@deepseek-ai/dsh-tool-fs') as Promise<typeof import('@deepseek-ai/dsh-fs-patch')>,
]);
const chunkSize = 64 * 1024;
const basisLimit = 256 * 1024;
const errorCodes: Record<string, FsErrorCode> = {
    not_found: 'FS_NOT_FOUND', not_directory: 'FS_NOT_DIRECTORY', permission_denied: 'FS_PERMISSION_DENIED',
    not_regular_file: 'FS_NOT_REGULAR_FILE', already_exists: 'FS_ALREADY_EXISTS',
};
const normalize = (text: string) => text.replaceAll('\r\n', '\n');

function decode(bytes: Uint8Array, decoder = new TextDecoder('utf-8', { fatal: true }), stream = false) {
    try {
        if (bytes.includes(0)) throw Error('NUL byte in text');
        return decoder.decode(bytes, { stream });
    } catch (cause) {
        throw new FsError('Expected UTF-8 text', 'FS_NOT_TEXT', { cause });
    }
}

function guard(expected?: FsWriteIntent) {
    return expected?.kind === 'createIfAbsent' ? { create_only: true } : { expected_version: expected?.version };
}

const replaceVersion = (version: FsVersion): FsWriteIntent => ({ kind: 'replaceIfVersion', version });

export default class AscFileSystem extends FileSystem {
    constructor(ctx: Context) { super(ctx); }

    private async call(name: string, path: string, args: object, signal?: AbortSignal, target?: FsTarget) {
        try {
            const branch = currentBranch(this.ctx);
            if (target && this.identity(target)[0] !== branch.id) throw Error('File target belongs to another branch');
            const { value } = await operation(branch, name, { path, regular_only: true, ...args }, signal);
            if (value?.conflict === 'same_target') throw new FsError('Source and destination are the same file', 'FS_SAME_TARGET');
            if (value?.conflict === 'stale') throw new FsError('File changed since it was observed', 'FS_STALE_VERSION');
            if (value?.conflict === 'exists') throw new FsError('File already exists', 'FS_NOT_OBSERVED');
            return value;
        } catch (cause) {
            if (cause instanceof FsError) throw cause;
            const category = cause instanceof ExecutionError ? cause.error_category : undefined;
            const code = signal?.aborted ? 'FS_ABORTED' : category === 'already_exists' && 'create_only' in args
                ? 'FS_NOT_OBSERVED' : category ? errorCodes[category] ?? 'FS_IO_ERROR' : 'FS_IO_ERROR';
            throw new FsError(cause instanceof Error ? cause.message : String(cause), code, { cause });
        }
    }

    private identity(target: FsTarget): [string, string] { return JSON.parse(target.targetKey); }
    private target(branch: string, path: string): FsTarget {
        return { targetKey: FsTargetKey(JSON.stringify([branch, path])), displayPath: path };
    }

    async resolve(path: string, opts?: { cwd?: string; signal?: AbortSignal }): Promise<FsTarget> {
        const branch = currentBranch(this.ctx);
        const absolute = posix.resolve(opts?.cwd ?? branch.cwd, path);
        const value = await this.call('resolve_path', runtimePath(branch, absolute), {}, opts?.signal);
        return this.target(branch.id, value.path);
    }

    processPath(target: FsTarget): string { return this.identity(target)[1]; }
    fileUrl(target: FsTarget): string { return pathToFileURL(this.processPath(target)).href; }

    contains(parent: FsTarget, child: FsTarget): boolean {
        const [branch, root] = this.identity(parent);
        const [childBranch, path] = this.identity(child);
        const relative = posix.relative(root, path);
        return branch === childBranch && relative !== '..' && !relative.startsWith('../');
    }

    async stat(target: FsTarget, signal?: AbortSignal): Promise<FsInfo | undefined> {
        return await this.call('stat_path', this.processPath(target), {}, signal, target) ?? undefined;
    }

    async lstat(path: string, opts?: { cwd?: string }, signal?: AbortSignal): Promise<FsPathInfo | undefined> {
        const branch = currentBranch(this.ctx);
        const absolute = posix.resolve(opts?.cwd ?? branch.cwd, path);
        return await this.call('stat_path', runtimePath(branch, absolute), { follow: false }, signal) ?? undefined;
    }

    async listDir(target: FsTarget, signal?: AbortSignal): Promise<FsDirEntry[]> {
        const [branch, path] = this.identity(target);
        const { entries } = await this.call('list_directory', path, {}, signal, target);
        return Promise.all(entries.map(async ({ name, type }: { name: string; type: FsPathInfo['type'] }) => {
            const child = posix.join(path, name);
            if (type !== 'symlink') return { name, type, target: this.target(branch, child) };
            const resolved = await this.resolve(child, { signal });
            const info = await this.stat(resolved, signal);
            return { name, ...info, type: info?.type ?? 'other', target: resolved };
        }));
    }

    async readBytes(target: FsTarget, signal: AbortSignal | undefined, maxBytes: number): Promise<Buffer> {
        const value = await this.call('read_file', this.processPath(target), {
            byte_range: { offset: 0, limit: Number.isFinite(maxBytes) ? maxBytes : undefined },
        }, signal, target);
        if (value.has_more) throw new FsError('File exceeds the byte limit', 'FS_TOO_LARGE');
        return value.bytes;
    }

    async readByteRange(target: FsTarget, range: { offset: number; length: number }, signal?: AbortSignal): Promise<Buffer> {
        return (await this.call('read_file', this.processPath(target), {
            byte_range: { offset: range.offset, limit: range.length },
        }, signal, target)).bytes;
    }

    async readText(target: FsTarget, signal?: AbortSignal): Promise<string> {
        return decode(await this.readBytes(target, signal, Infinity));
    }

    async streamText(target: FsTarget, signal?: AbortSignal): Promise<AsyncIterable<string>> {
        const read = this.readByteRange.bind(this, target);
        return (async function* () {
            const decoder = new TextDecoder('utf-8', { fatal: true });
            let offset = 0;
            for (;;) {
                const bytes = await read({ offset, length: chunkSize }, signal);
                const text = decode(bytes, decoder, bytes.length === chunkSize);
                if (text.length) yield text;
                if (bytes.length < chunkSize) break;
                offset += bytes.length;
            }
        })();
    }

    async writeBytes(target: FsTarget, bytes: Uint8Array, expected?: FsWriteIntent, signal?: AbortSignal) {
        const { created, version } = await this.call('write_file', this.processPath(target), {
            bytes, create_parents: true, ...guard(expected),
        }, signal, target);
        return { operation: created ? 'create' as const : 'update' as const, version };
    }

    private async basis(target: FsTarget, signal?: AbortSignal): Promise<string | null> {
        try { return normalize(decode(await this.readBytes(target, signal, basisLimit - 1))); }
        catch (error) {
            if (error instanceof FsError && ['FS_NOT_FOUND', 'FS_TOO_LARGE', 'FS_NOT_TEXT'].includes(error.code)) return null;
            throw error;
        }
    }

    async writeText(target: FsTarget, content: string, expected?: FsWriteIntent, signal?: AbortSignal) {
        const before = expected?.kind === 'createIfAbsent' ? null : await this.basis(target, signal);
        return { ...await this.writeBytes(target, Buffer.from(content), expected, signal), before, after: normalize(content) };
    }

    private async snapshot(target: FsTarget, expected?: { version: FsVersion }, signal?: AbortSignal) {
        const info = await this.stat(target, signal);
        if (expected && expected.version !== info?.version) throw new FsError('File changed since it was observed', 'FS_STALE_VERSION');
        if (!info) throw new FsError('File does not exist', 'FS_NOT_FOUND');
        const raw = await this.readText(target, signal);
        return { raw, before: normalize(raw), version: info.version };
    }

    private patched(before: string, hunks: Parameters<InstanceType<typeof FileSystem>['patchText']>[1]) {
        const result = applyHunks(before, hunks);
        if (!result.ok) throw new FsError(`Patch did not match at line ${result.failure.hunkLineNumber}`, 'FS_PATCH_MISMATCH');
        return result.after;
    }

    async editText(target: FsTarget, edit: Parameters<InstanceType<typeof FileSystem>['editText']>[1], expected?: { version: FsVersion }, signal?: AbortSignal) {
        const { raw, before, version } = await this.snapshot(target, expected, signal);
        const oldText = normalize(edit.oldString);
        const newText = normalize(edit.newString);
        if (!oldText || !before.includes(oldText)) throw new FsError('Could not find exact text', 'FS_EDIT_NOT_FOUND');
        const parts = before.split(oldText);
        if (!edit.replaceAll && parts.length !== 2) throw new FsError('Text matched more than once', 'FS_AMBIGUOUS_EDIT');
        const after = parts.join(newText);
        const result = raw === before
            ? await this.call('replace_text', this.processPath(target), {
                expected_version: version, replacements: [{ old_text: oldText, new_text: newText, match: edit.replaceAll ? 'all' : 'exactly_one' }],
            }, signal, target)
            : await this.writeBytes(target, Buffer.from(after.replaceAll('\n', '\r\n')), replaceVersion(version), signal);
        return { version: result.version, before, after };
    }

    async patchText(target: FsTarget, hunks: Parameters<InstanceType<typeof FileSystem>['patchText']>[1], expected?: { version: FsVersion }, signal?: AbortSignal) {
        const { raw, before, version } = await this.snapshot(target, expected, signal);
        const after = this.patched(before, hunks);
        const bytes = Buffer.from(raw === before ? after : after.replaceAll('\n', '\r\n'));
        const written = await this.writeBytes(target, bytes, replaceVersion(version), signal);
        return { version: written.version, before, after };
    }

    async deleteFile(target: FsTarget, expected?: { version: FsVersion }, signal?: AbortSignal) {
        const before = await this.basis(target, signal);
        await this.call('delete_file', this.processPath(target), { expected_version: expected?.version }, signal, target);
        return { before };
    }

    async moveFile(source: FsTarget, target: FsTarget, opts: Parameters<InstanceType<typeof FileSystem>['moveFile']>[2], signal?: AbortSignal): Promise<FsMoveOutcome> {
        if (source.targetKey === target.targetKey) throw new FsError('Source and destination are the same file', 'FS_SAME_TARGET');
        if (this.identity(source)[0] !== this.identity(target)[0]) throw new FsError('Targets belong to different branches', 'FS_IO_ERROR');
        const { raw, before, version } = await this.snapshot(source, opts.expectedSource, signal);
        const after = opts.hunks ? this.patched(before, opts.hunks) : before;
        const content = raw === before ? after : after.replaceAll('\n', '\r\n');
        const bytes = Buffer.from(content);
        const destBefore = opts.expectedDestination?.kind === 'createIfAbsent' || bytes.length >= basisLimit ? null : await this.basis(target, signal);
        const value = await this.call('move_file', this.processPath(target), {
            source: this.processPath(source), source_version: version, bytes, create_parents: true,
            ...guard(opts.expectedDestination),
        }, signal, target);
        const sourceBefore = Buffer.byteLength(before) < basisLimit ? before : null;
        const destination = { operation: value.created ? 'create' as const : 'update' as const, version: value.version, before: destBefore, after };
        const failure = value.source_failure;
        if (!failure) return { sourceBefore, destination, sourceDeleted: true };
        return { sourceBefore, destination, sourceDeleted: false, sourceFailure: { code: errorCodes[failure.category] ?? 'FS_IO_ERROR', message: failure.message } };
    }
}
