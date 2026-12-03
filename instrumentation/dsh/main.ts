import { randomUUID } from 'node:crypto';
import { parseArgs } from 'node:util';
import { createHost, type ProductDriver } from '../core/index.ts';
import { dshModules } from './installation.ts';
import { executionProfile, registerBranch } from './execution.ts';

// Structural types for the dsh API loaded from the discovered installation.
type Text = { type: string; text?: string };
type Prompt = { content: { type: 'text'; text: string }[]; source: { kind: 'user' } };
type SessionEvent =
    | { type: 'user/message'; seq: number; data: { role: string; content: Text[]; source: { kind: string } } }
    | { type: 'assistant/message'; seq: number; data: { message: { content: Text[] } } }
    | { type: 'turn/end'; data: { reason: { kind: string; error?: { message: string } } } };
type AgentHandle = {
    agent: {
        followup(message: unknown): void;
        cancel(cause: { kind: 'user' }): void;
        whenIdle(): Promise<void>;
    };
    dispose(): Promise<void>;
};
type Model = { provider: string; model: string };
type Context = {
    agentDefaultModel: { currentSelection(): Model };
    agents: {
        create(options: {
            sessionId: string;
            meta: { cwd: string };
            agentOptions: Model;
        }): Promise<AgentHandle>;
    };
    on(name: 'session/event', listen: (session: { id: string }, event: SessionEvent) => void): void;
    sessionPersistence: { stat(id: string): Promise<{ location?: { path?: string } } | undefined> };
};

const { positionals: [socketPath, agentId = 'agent'], values } = parseArgs({
    allowPositionals: true,
    options: { model: { type: 'string' } },
});
if (!socketPath) throw Error('dsh instrumentation requires an Agent socket path');
let agentOptions: Model | undefined;
if (values.model) {
    const slash = values.model.indexOf('/');
    if (slash < 1 || slash === values.model.length - 1) throw Error('--model must use provider/model syntax');
    agentOptions = { provider: values.model.slice(0, slash), model: values.model.slice(slash + 1) };
}

const taskId = process.env.ASCOUT_TASK_ID ?? '';
const host = createHost({ socketPath, agentId, taskId, serviceName: 'ascout-dsh' });
const modules = dshModules();
const [{ runProfile }, { initProfile, resolveProfileDir, loadLayeredEnv }, { createUserMessage }] = await Promise.all([
    modules.profileBoot(),
    modules.load('@deepseek-ai/dsh-app-boot'),
    modules.load('@deepseek-ai/dsh-llm/message'),
]);
const profile = 'ascout';
const environment = loadLayeredEnv('dsh');
initProfile(resolveProfileDir(profile), ['@deepseek-ai/dsh-base']);
const overlay = executionProfile(host.ascProxy, taskId, modules);
type Profile = { ctx: Context; shutdown: { shutdown(code: number): Promise<void> } };
const { ctx, shutdown }: Profile = await runProfile({ environment, profile, patchFiles: [overlay.path], args: [] })
    .catch((error: unknown) => { overlay.dispose(); throw error; });

let branch: { id: string; sessionId: string; cwd: string; handle: AgentHandle; unregister(): void } | undefined;
let reference: (NonNullable<ReturnType<ProductDriver['sessionReference']>> & { driver: 'dsh' }) | undefined;

ctx.on('session/event', (session, event) => {
    if (session.id !== branch?.sessionId) return;
    const branch_id = branch.id;
    if (event.type === 'user/message') {
        if (event.data.source.kind === 'user') {
            host.track(host.report({ message: 'transcript', branch_id, entry: event.data, session_entry_id: String(event.seq) }));
        }
    } else if (event.type === 'assistant/message') {
        const { message } = event.data;
        const text = message.content.filter(block => block.type === 'text').map(block => block.text).join('');
        if (text) host.track(host.report({ message: 'output', branch_id, text }));
        host.track(host.report({ message: 'transcript', branch_id, entry: message, session_entry_id: String(event.seq) }));
    } else if (event.type === 'turn/end') {
        const { reason } = event.data;
        if (reason.kind === 'error' || reason.kind === 'blocked') {
            host.track(host.report({ message: 'turn_failed', branch_id, reason: reason.error?.message ?? reason.kind }));
        }
        host.track(host.report({ message: 'turn_completed', branch_id }));
    }
});

function prompt(branchId: string, text: unknown) {
    if (!branch || branch.id !== branchId) throw Error('Only the authority accepts user input');
    if (typeof text !== 'string') throw Error('Expected a text prompt');
    const input: Prompt = { content: [{ type: 'text', text }], source: { kind: 'user' } };
    branch.handle.agent.followup(createUserMessage(input));
}

async function closeBranch(branchId: string) {
    const current = branch;
    if (!current || current.id !== branchId) return;
    try { await current.handle.dispose(); }
    finally { current.unregister(); branch = undefined; }
    const file = (await ctx.sessionPersistence.stat(current.sessionId))?.location?.path;
    if (file) reference = { file, id: current.sessionId, cwd: current.cwd, driver: 'dsh' };
}

const driver: ProductDriver = {
    capabilities: {
        preExecutionInterception: false,
        localDecisionEvaluation: false,
        modelInferencePreExecutionInterception: false,
        subagentPreExecutionInterception: false,
        checkpointContinuation: false,
        independentCandidateSession: false,
        cancelCompletion: true,
        toolResultInjection: false,
    },
    sessionReference: () => reference,
    async handle(command) {
        const branch_id = command.branch_id;
        switch (command.command) {
            case 'start_branch': {
                if (branch || command.role !== 'authority' || typeof command.workspace !== 'string') {
                    throw Error('dsh requires one authority branch with a workspace');
                }
                const cwd = command.workspace;
                const sessionId = randomUUID();
                const unregister = registerBranch(sessionId, { id: branch_id, cwd });
                try {
                    const handle = await ctx.agents.create({
                        sessionId, meta: { cwd }, agentOptions: agentOptions ?? ctx.agentDefaultModel.currentSelection(),
                    });
                    branch = { id: branch_id, sessionId, cwd, handle, unregister };
                } catch (error) {
                    unregister();
                    throw error;
                }
                await host.report({ message: 'branch_created', branch_id });
                await host.report({ message: 'branch_started', branch_id });
                await host.report({ message: 'branch_ready', branch_id });
                if (command.prompt && !host.closing) prompt(branch_id, command.prompt);
                return;
            }
            case 'prompt':
                if (!host.closing) prompt(branch_id, command.prompt);
                return;
            case 'abort':
                if (branch?.id === branch_id) {
                    branch.handle.agent.cancel({ kind: 'user' });
                    await branch.handle.agent.whenIdle();
                }
                return;
            case 'cleanup':
                await closeBranch(branch_id);
                await host.report({ message: 'agent_session_released', branch_id });
                await host.report({ message: 'branch_released', branch_id });
                return;
            case 'get_commands':
                await host.report({ message: 'commands_listed', branch_id, request_id: command.request_id, commands: [] });
                return;
            case 'local_policy':
                return;
            default:
                throw Error(`Unsupported dsh command: ${command.command}`);
        }
    },
    cancelPending(branchId) {
        if (branch && (branchId === undefined || branchId === branch.id)) branch.handle.agent.cancel({ kind: 'user' });
    },
    async abortSessions() { await branch?.handle.agent.whenIdle(); },
    branches: () => branch ? [branch.id] : [],
    closeBranch,
    close() {},
};

let status = 1;
try {
    status = await host.run(driver);
} finally {
    try { await shutdown.shutdown(status); }
    finally { overlay.dispose(); }
}
