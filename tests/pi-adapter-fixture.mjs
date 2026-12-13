import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {mkdir, rm, writeFile} from 'node:fs/promises';
import {createServer} from 'node:net';
import {join} from 'node:path';
import {piRoot, projectRoot, tempRoot, waitFor} from './control-plane-fixture.mjs';

const resolver = join(piRoot, 'packages/coding-agent/src/experimental/source-resolver.ts');
export const runtimeTool = {name: 'runtime_tool', description: 'fixture', parameters: {type: 'object'}};

export async function piAdapter(t, source, {execution, tools = [], env = {}} = {}) {
    const root = tempRoot('as-pi-');
    const sockets = new Set(), servers = [];
    let child, client, exited, stderr = '';
    t.after(async () => {
        try {
            client?.destroy();
            if (child?.pid && child.exitCode === null && child.signalCode === null) {
                const timer = setTimeout(() => child.kill('SIGKILL'), 2000);
                try { await exited; } finally { clearTimeout(timer); }
            }
            for (const socket of sockets) socket.destroy();
            await Promise.all(servers.map(server => new Promise(resolve => server.close(resolve))));
        } finally { await rm(root, {recursive: true, force: true}); }
    });
    await mkdir(join(root, 'packages/coding-agent/src'), {recursive: true});
    await mkdir(join(root, 'agent-dir'), {recursive: true});
    await mkdir(join(root, 'packages/agent/src'), {recursive: true});
    await writeFile(join(root, 'packages/agent/src/index.ts'), `export {runToolCall} from '${join(piRoot, 'packages/agent/src/agent-loop.ts')}';\n`);
    await mkdir(join(root, 'node_modules/typebox'), {recursive: true});
    await writeFile(join(root, 'package.json'), '{"type":"module"}');
    await writeFile(join(root, 'node_modules/typebox/index.js'), 'exports.Type={Unsafe:x=>x};');
    await writeFile(join(root, 'packages/coding-agent/src/index.ts'), `
export {SessionManager} from '${join(piRoot, 'packages/coding-agent/src/core/session-manager.ts')}';
export {convertToLlm} from '${join(piRoot, 'packages/coding-agent/src/core/messages.ts')}';
import {SessionManager} from '${join(piRoot, 'packages/coding-agent/src/core/session-manager.ts')}';
export const ModelRuntime = {create: async () => ({})}, resolveCliModel = () => ({});
export const SettingsManager = {create: () => ({})}, getAgentDir = () => ${JSON.stringify(root)};
export class DefaultResourceLoader {
    constructor({extensionFactories}) {
        this.extensionFactories = extensionFactories;
        this.api = {getCommands: () => []};
    }
    async reload() {
        for (const factory of this.extensionFactories) factory(this.api);
    }
}
function fixtureStream(_model, {response, events}) {
    if (!events) return {result: async () => response, async *[Symbol.asyncIterator]() {}};
    const {promise, resolve} = Promise.withResolvers();
    return {
        result: () => promise,
        async *[Symbol.asyncIterator]() {
            try { yield* events; } finally { resolve(response); }
        },
    };
}
function streamMessage(session, response, signal) {
    return session.agent.streamFunction(
        {provider: 'fixture', id: 'fixture'}, {messages: session.messages, response}, {signal},
    );
}
export async function createAgentSession(options) {
    if ('beforeModelInference' in options) throw Error('Inference hook reached the Pi SDK');
    const result = await createFixtureSession(options);
    result.session.agent.streamFunction = fixtureStream;
    return result;
}
${source(root)}
`);
    async function listen(name, onConnection) {
        const server = createServer(socket => {
            sockets.add(socket);
            socket.on('close', () => sockets.delete(socket));
            onConnection(socket);
        });
        servers.push(server);
        const address = join(root, name);
        server.listen(address);
        await once(server, 'listening');
        return address;
    }
    const executionPath = execution && await listen('execution.sock', socket => {
        let input = '';
        const receive = chunk => {
            input += chunk;
            const end = input.indexOf('\n');
            if (end < 0) return;
            socket.off('data', receive);
            Promise.resolve(execution(JSON.parse(input.slice(0, end)), socket)).catch(error => {
                stderr += String(error); socket.destroy();
            });
        };
        socket.on('data', receive);
    });
    const messages = [];
    const socketPath = await listen('agent.sock', socket => {
        client = socket;
        let bytes = Buffer.alloc(0);
        socket.on('data', chunk => {
            bytes = Buffer.concat([bytes, chunk]);
            while (bytes.length >= 4 && bytes.length >= bytes.readUInt32BE(0) + 4) {
                const end = bytes.readUInt32BE(0) + 4;
                messages.push(JSON.parse(bytes.subarray(4, end)).payload);
                bytes = bytes.subarray(end);
            }
        });
    });
    child = spawn(process.execPath, ['--no-warnings', '--import', resolver, join(projectRoot, 'instrumentation/pi/main.ts'), socketPath, 'agent'], {
        env: {...process.env, PI_CODING_AGENT_DIR: join(root, 'agent-dir'), ...env, ASCOUT_PI_ROOT: root, ASCOUT_SESSION_FILE: join(root, 'session.jsonl'), ASCOUT_RUNTIME_TOOLS: JSON.stringify(tools)},
        stdio: ['ignore', 'ignore', 'pipe'],
    });
    child.stderr.on('data', chunk => { stderr += chunk; });
    exited = once(child, 'exit').then(([code, signal]) => ({code, signal}));
    exited.catch(() => {});
    return {root, executionPath, child, exited, messages, stderr: () => stderr,
        end: () => client.end(),
        send(payload, kind = 'command') {
            const body = Buffer.from(JSON.stringify({kind, payload}));
            const header = Buffer.alloc(4);
            header.writeUInt32BE(body.length);
            client.write(Buffer.concat([header, body]));
        },
        async wait(predicate) {
            return waitFor(() => {
                const match = messages.find(predicate);
                if (match) return match;
                if (child.exitCode !== null || child.signalCode !== null) throw Error(stderr);
            }, 'Pi protocol message', 5000).catch(error => {
                throw Error(`${error.message}; received ${JSON.stringify(messages)}; ${stderr}`, {cause: error});
            });
        },
    };
}
