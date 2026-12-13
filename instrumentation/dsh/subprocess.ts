import { constants } from 'node:os';
import { posix } from 'node:path';
import { PassThrough } from 'node:stream';
import type { Context } from '@deepseek-ai/cordis';
import type { SubprocessHandle, SubprocessOutcome, SubprocessOutputMode, SubprocessSpawnSpec } from '@deepseek-ai/dsh-subprocess';
import { ExecutionError } from '../core/asc-proxy.ts';
import { currentBranch, modules, operation, runtimePath } from './execution.ts';

const local = '@deepseek-ai/dsh-subprocess-local';
const [{ SubprocessRuntime, SubprocessExecutableNotFoundError }, { OutputCollector }] = await Promise.all([
    modules.load('@deepseek-ai/dsh-subprocess', local) as Promise<typeof import('@deepseek-ai/dsh-subprocess')>,
    modules.load(`${local}/output`) as Promise<typeof import('@deepseek-ai/dsh-subprocess-local/output')>,
]);
const quote = (arg: string) => `'${arg.replaceAll("'", "'\\''")}'`;
function unwrapBashCommand(argv: readonly string[]): string | undefined {
    if (argv.length !== 3 || argv[1] !== '-c') return undefined;
    return posix.basename(argv[0]) === 'bash' ? argv[2] : undefined;
}

function output(name: 'stdout' | 'stderr', mode: SubprocessOutputMode) {
    const pipe = mode === 'pipe' ? new PassThrough() : undefined;
    const collector = typeof mode === 'object' ? new OutputCollector(mode.maxBytes, name, undefined) : undefined;
    return {
        pipe, collector,
        push(bytes: Buffer) {
            if (pipe) pipe.write(bytes);
            else if (collector) collector.push(bytes);
            else process[name].write(bytes);
        },
    };
}

export default class AscSubprocessRuntime extends SubprocessRuntime {
    private readonly lifetime = new AbortController();
    private readonly live = new Set<Promise<SubprocessOutcome>>();

    constructor(ctx: Context) {
        super(ctx);
        ctx.effect(() => async () => {
            this.lifetime.abort();
            await Promise.allSettled(this.live);
        });
    }

    async resolveExecutable(command: string, env?: Readonly<Record<string, string>>, signal?: AbortSignal): Promise<string> {
        const branch = currentBranch(this.ctx);
        if (command.includes('/') && !posix.isAbsolute(command)) {
            throw new SubprocessExecutableNotFoundError(`Relative executable path: ${command}`);
        }
        const lookup = posix.isAbsolute(command)
            ? `test -f ${quote(command)} && test -x ${quote(command)} && realpath -- ${quote(command)}`
            : `p=$(type -P -- ${quote(command)}) && realpath -- "$p"`;
        const chunks: Buffer[] = [];
        const { exit_code, policy_denial } = await operation(branch, 'exec', { command: lookup, env }, signal, event => {
            if (event.stream === 'stdout') chunks.push(event.bytes);
        });
        if (policy_denial) throw new ExecutionError(policy_denial, 'failed', 'permission_denied');
        if (exit_code !== 0) throw new SubprocessExecutableNotFoundError(`Executable not found: ${command}`);
        return Buffer.concat(chunks).toString('utf8').replace(/\n$/, '');
    }

    async terminalEnvironment(signal?: AbortSignal) {
        signal?.throwIfAborted();
        return { platform: 'posix' as const };
    }

    async spawnTerminal(): Promise<never> {
        throw Error('AScout Runtime does not provide a PTY');
    }

    spawn(spec: SubprocessSpawnSpec): SubprocessHandle {
        spec.signal?.throwIfAborted();
        if (!spec.argv[0] || spec.argv.some(arg => arg.includes('\0')) || !posix.isAbsolute(spec.cwd)
            || !Number.isFinite(spec.graceMs) || spec.graceMs <= 0) throw Error('Invalid subprocess specification');
        if (spec.stdio.stdin === 'pipe' || spec.stdio.control) throw Error('AScout Runtime exec supports batch input only');
        const branch = currentBranch(this.ctx);
        const controller = new AbortController();
        const signal = AbortSignal.any([controller.signal, this.lifetime.signal, ...(spec.signal ? [spec.signal] : [])]);
        signal.throwIfAborted();
        const streams = { stdout: output('stdout', spec.stdio.stdout), stderr: output('stderr', spec.stdio.stderr) };
        const env = spec.env && Object.fromEntries(Object.entries(spec.env).map(([name, value]) => [name, value ?? null]));
        const bashScript = unwrapBashCommand(spec.argv);
        let quiescent = false;
        const done: Promise<SubprocessOutcome> = operation(branch, 'exec', {
            ...(bashScript !== undefined ? { command: bashScript } : { argv: [...spec.argv] }),
            cwd: runtimePath(branch, spec.cwd), env,
            input: typeof spec.stdio.stdin === 'object' ? Buffer.from(spec.stdio.stdin.data) : undefined,
        }, signal, event => streams[event.stream]?.push(event.bytes), bashScript !== undefined).then(({ exit_code, policy_denial }) => {
            quiescent = true;
            if (policy_denial) streams.stderr.push(Buffer.from(`\n${policy_denial}\n`));
            if (exit_code >= 0) return { exitCode: exit_code, signal: null };
            const name = Object.entries(constants.signals).find(([, value]) => value === -exit_code)?.[0];
            return { exitCode: null, signal: (name as NodeJS.Signals | undefined) ?? null };
        }, error => {
            if (error instanceof ExecutionError && error.status === 'cancelled') {
                quiescent = true;
                return { exitCode: null, signal: 'SIGKILL' as const };
            }
            throw error;
        }).finally(() => {
            streams.stdout.pipe?.end();
            streams.stderr.pipe?.end();
            this.live.delete(done);
        });
        this.live.add(done);
        void done.catch(() => {});
        const { stdout, stderr } = streams;
        return {
            stdin: undefined, control: undefined, stdout: stdout.pipe, stderr: stderr.pipe, done,
            collected: { ...(stdout.collector && { stdout: stdout.collector }), ...(stderr.collector && { stderr: stderr.collector }) },
            terminate() { controller.abort(); },
            async waitForExit(waitSignal) {
                if (quiescent) return true;
                if (waitSignal?.aborted) return false;
                const cancelled = Promise.withResolvers<boolean>();
                const abort = () => cancelled.resolve(false);
                waitSignal?.addEventListener('abort', abort, { once: true });
                try { return await Promise.race([done.then(() => true), cancelled.promise]); }
                finally { waitSignal?.removeEventListener('abort', abort); }
            },
        };
    }
}
