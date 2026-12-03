import { randomUUID } from 'node:crypto';
import type { AskUserQuestionAnswer, AskUserQuestionItem } from '@deepseek-ai/dsh-user-questions';

type Prompt = { kind: 'confirm' | 'select' | 'input'; title: string; message_text?: string; options?: string[] };
type Pending = { branch: string; finish(answer?: unknown): void; cancel(): void };

export function interaction(report: (event: Record<string, unknown>) => Promise<void>) {
    const pending = new Map<string, Pending>();

    function request(branch: string, prompt: Prompt, signal?: AbortSignal): Promise<unknown> {
        if (signal?.aborted) return Promise.resolve(undefined);
        const prompt_id = randomUUID();
        return new Promise(resolve => {
            const finish = (answer?: unknown) => {
                if (!pending.delete(prompt_id)) return;
                signal?.removeEventListener('abort', cancel);
                resolve(answer);
            };
            const cancel = () => {
                finish();
                void report({ message: 'ui_prompt_cancelled', branch_id: branch, prompt_id }).catch(() => {});
            };
            pending.set(prompt_id, { branch, finish, cancel });
            signal?.addEventListener('abort', cancel, { once: true });
            // The control plane keeps candidate prompts hidden until it changes authority.
            void report({ message: 'ui_prompt_requested', branch_id: branch, prompt_id,
                options: [], message_text: null, ...prompt }).catch(() => finish());
        });
    }

    return {
        answer(branch: string, id: unknown, answer: unknown, cancelled: unknown) {
            const item = typeof id === 'string' ? pending.get(id) : undefined;
            if (item?.branch === branch) item.finish(cancelled ? undefined : answer);
        },
        cancel(branch?: string) {
            for (const item of pending.values()) if (branch === undefined || item.branch === branch) item.cancel();
        },
        async approve(branch: string, tool: string, reason?: string, signal?: AbortSignal) {
            const answer = await request(branch, { kind: 'confirm', title: `Allow ${tool}?`, message_text: reason }, signal);
            return answer === true ? 'allowed-once' : answer === false ? 'rejected' : 'cancelled';
        },
        async ask(branch: string, questions: AskUserQuestionItem[], signal?: AbortSignal): Promise<AskUserQuestionAnswer | undefined> {
            const answers: AskUserQuestionAnswer['answers'] = [];
            for (const question of questions) {
                const options = question.options ?? [];
                const selected: string[] = [];
                const title = question.header ? `${question.header} — ${question.question}` : question.question;
                let custom: string | undefined;
                if (question.multiSelect && options.length) {
                    for (const { label, description } of options) {
                        const picked = await request(branch, { kind: 'confirm', title: `${title}: ${label}`,
                            message_text: [question.detail, description].filter(Boolean).join('\n') }, signal);
                        if (typeof picked !== 'boolean') return;
                        if (picked) selected.push(label);
                    }
                    if (!selected.length) return;
                } else if (options.length) {
                    const descriptions = options.flatMap(({ label, description }) => description ? [`${label}: ${description}`] : []);
                    const picked = await request(branch, { kind: 'select', title,
                        message_text: [question.detail, ...descriptions].filter(Boolean).join('\n'),
                        options: options.map(option => option.label) }, signal);
                    if (typeof picked !== 'string' || !options.some(option => option.label === picked)) return;
                    selected.push(picked);
                } else {
                    const text = await request(branch, { kind: 'input', title, message_text: question.detail }, signal);
                    if (typeof text !== 'string' || !text.trim()) return;
                    custom = text;
                }
                answers.push({ id: question.id, selected, ...(custom !== undefined && { custom }) });
            }
            return { answers };
        },
    };
}
