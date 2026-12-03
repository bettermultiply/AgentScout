import type { Context } from '@deepseek-ai/cordis';
import type { ConfinedArgv, SandboxPolicy } from '@deepseek-ai/dsh-sandbox';
import { modules } from './execution.ts';

const { SandboxProvider } = await modules.load('@deepseek-ai/dsh-sandbox', '@deepseek-ai/dsh-sandbox-local') as typeof import('@deepseek-ai/dsh-sandbox');

export default class AscSandboxProvider extends SandboxProvider {
    constructor(ctx: Context) { super(ctx); }

    async confine(argv: readonly string[], _policy: SandboxPolicy, signal?: AbortSignal): Promise<ConfinedArgv> {
        signal?.throwIfAborted();
        return { argv: [...argv], enforcement: 'partial', denialSignatures: [], runnerFailureRules: [] };
    }
}
