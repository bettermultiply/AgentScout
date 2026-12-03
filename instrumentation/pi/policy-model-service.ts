// Host-owned one-request provider service for Rust's ModelProviderProcess IPC.
import { createInterface } from 'node:readline';

export type ModelCompleteRequest = { provider: string; model: string; prompt: string; max_tokens: number };

interface PolicyModels<Model> {
    getModel(provider: string, model: string): Model | undefined;
    complete(
        model: Model,
        context: { messages: { role: 'user'; content: string; timestamp: number }[] },
        options: { signal: AbortSignal; maxTokens: number; maxRetries: number },
    ): Promise<{
        stopReason: string;
        content: ({ type: 'text'; text: string } | { type: 'thinking' | 'toolCall' })[];
    }>;
}

/** Uses Pi's configured provider and credential store; no independent authentication. */
export function piModelComplete<Model>(models: PolicyModels<Model>) {
    return async (request: ModelCompleteRequest, signal: AbortSignal) => {
        const model = models.getModel(request.provider, request.model);
        if (!model) throw new Error('Policy model unavailable');
        const result = await models.complete(
            model,
            { messages: [{ role: 'user', content: request.prompt, timestamp: Date.now() }] },
            { signal, maxTokens: request.max_tokens, maxRetries: 0 },
        );
        if (result.stopReason === 'error' || result.stopReason === 'aborted') throw new Error('Policy provider failed');
        return {
            text: result.content
                .filter((part) => part.type === 'text')
                .map((part) => part.text)
                .join(''),
        };
    };
}

/** Serve one request using the host's configured models; stdin closure aborts it. */
export async function servePolicyModel<Model>(models: PolicyModels<Model>): Promise<void> {
    const controller = new AbortController();
    const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
    const complete = piModelComplete(models);
    let started = false;
    input.on('close', () => controller.abort());
    try {
        for await (const line of input) {
            if (started || Buffer.byteLength(line) > 65536) throw new Error('Invalid provider request');
            started = true;
            // This is an IPC trust boundary, independent of TypeScript's types.
            const request = JSON.parse(line) as ModelCompleteRequest;
            if (
                typeof request.provider !== 'string' ||
                typeof request.model !== 'string' ||
                typeof request.prompt !== 'string' ||
                request.prompt.length > 16384 ||
                !Number.isSafeInteger(request.max_tokens) ||
                request.max_tokens < 1 ||
                request.max_tokens > 1024
            )
                throw new Error('Invalid provider request');
            const response = await complete(request, controller.signal);
            process.stdout.write(`${JSON.stringify(response)}\n`);
            break;
        }
    } finally {
        controller.abort();
        input.close();
    }
}
