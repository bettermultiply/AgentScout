import {connect} from 'node:net';
import { carrier } from './telemetry.ts';
import {executionMessages, operationBody, writeExecution} from './execution-wire.ts';
export type ExecutionAccess = {transport:string;address:string;environment_id:string};
type Binding = {
    requested: boolean;
    cancelling: number;
    waiters: Set<(error?: unknown) => void>;
};
type ActiveExecution = {branch: string; abort: () => Promise<unknown>};
export type ActionEffectResolution =
    | { decision: 'discard' }
    | { decision: 'deliver'; override_output?: unknown };
export class ExecutionError extends Error {
    readonly error_category: string | undefined;
    readonly status: string;
    readonly action_net_accesses?: unknown;
    constructor(message: string, status: string, category?: string, actionNetAccesses?: unknown) {
        super(message);
        this.status = status;
        this.error_category = category;
        this.action_net_accesses = actionNetAccesses;
    }
}
export class AscProxy {
    private readonly requestEnvironment?: (branch: string) => Promise<void>;
    constructor(requestEnvironment?: (branch: string) => Promise<void>) {
        this.requestEnvironment = requestEnvironment;
    }
    phase?: (payload: Record<string, unknown>) => void;
    private control?:ReturnType<typeof connect>;
    private outgoing=Promise.resolve();
    error?:unknown;
    async open(path:string){
        const socket=connect({path,allowHalfOpen:true});this.control=socket;
        socket.on('error',error=>{this.error=error;socket.destroy()});
        await new Promise<void>((resolve,reject)=>{socket.once('connect',resolve);socket.once('error',reject)});
    }
    destroy(){this.control?.destroy()}
    requireControl() {
        if (!this.control || this.control.destroyed || this.control.readableEnded) {
            throw this.error ?? Error('Control connection closed');
        }
    }
    async send(wire:unknown){
        const socket=this.control;if(!socket||socket.destroyed)return;
        const bytes=Buffer.from(JSON.stringify(wire)),header=Buffer.alloc(4);header.writeUInt32BE(bytes.length);
        this.outgoing=this.outgoing.then(()=>new Promise<void>((resolve,reject)=>{
            if(socket.destroyed){resolve();return}
            socket.write(Buffer.concat([header,bytes]),error=>error?reject(error):resolve());
        })).catch(error=>{this.error=error;socket.destroy()});
        await this.outgoing;
    }
    async *messages(){
        if(!this.control)throw Error('Control connection not open');
        let buffer=Buffer.alloc(0);
        for await(const chunk of this.control.iterator({destroyOnReturn:false})){
            buffer=Buffer.concat([buffer,chunk]);
            while(buffer.length>=4){
                const length=buffer.readUInt32BE(0);if(length>16777216)throw Error('Protocol frame too large');
                if(buffer.length<length+4)break;
                const wire=JSON.parse(buffer.subarray(4,length+4).toString());buffer=buffer.subarray(length+4);
                yield wire;
            }
        }
        if(buffer.length)throw Error('Truncated control frame');
    }
    async close(){await this.outgoing;const socket=this.control;if(socket&&!socket.destroyed)await new Promise<void>(resolve=>socket.end(resolve))}
    private accesses=new Map<string,ExecutionAccess>();
    private bindings = new Map<string, Binding>();
    private closing = false;
    private active = new Map<string, ActiveExecution>();
    private promotions = new Map<string, number>();
    private held = new Map<string, Set<() => void>>();
    private actionEffects = new Map<string, (resolution: ActionEffectResolution) => void>();
    effectReport?: (payload: {message: string; [field: string]: unknown}) => Promise<void>;

    resolveActionEffect(branch: string, action: string, generation: number, resolution: ActionEffectResolution) {
        this.actionEffects.get(JSON.stringify([branch, action, generation]))?.(resolution);
    }

    releaseWriteResults(branch: string, promotion: number) {
        this.promotions.set(branch, promotion);
        for (const release of this.held.get(branch) ?? []) release();
    }
    private sequences=new Map<string,number>();
    private operationSequence=0;
    private generations=new Map<string,number>();
    private cancelling=new Map<string,Promise<void>>();
    start(branch: string, access: ExecutionAccess | null | undefined, onDemand: boolean) {
        if (this.closing) return;
        if (onDemand && !access && !this.bindings.has(branch)) {
            this.bindings.set(branch, {requested: false, cancelling: 0, waiters: new Set()});
        }
        if (access) this.bind(branch, access);
    }
    bind(branch: string, access: ExecutionAccess | null | undefined) {
        if (access) this.accesses.set(branch, access);
        this.finishBinding(branch);
    }
    completeBinding(branch: string, access: ExecutionAccess | null | undefined) {
        // A reply may arrive after the branch was discarded or inherited its parent's access.
        if (this.bindings.has(branch)) this.bind(branch, access);
    }
    unbind(branch: string) {
        this.cancelBinding(branch, true);
        this.cancelActions(branch);
        this.accesses.delete(branch);
        this.promotions.delete(branch);
    }
    cancelActions(branch: string) {
        for (const active of this.active.values()) {
            if (active.branch === branch) void active.abort();
        }
    }
    transfer(from:string,to:string){
        const access=this.accesses.get(from);
        if (!access || !this.bindings.has(to)) throw Error('Parent environment handoff unavailable');
        this.unbind(from);
        this.bind(to, access);
    }
    environmentId(branch: string) { return this.accesses.get(branch)?.environment_id; }

    async ensureEnvironment(branch: string, signal?: AbortSignal) {
        signal?.throwIfAborted();
        if (this.closing) throw Error('Branch execution interrupted');
        if (this.accesses.has(branch)) return;
        const binding = this.bindings.get(branch);
        const request = this.requestEnvironment;
        if (binding && request) {
            if (binding.cancelling) throw Error('Environment binding cancelled');
            await new Promise<void>((resolve, reject) => {
                const finish = (error?: unknown) => {
                    binding.waiters.delete(finish);
                    signal?.removeEventListener('abort', abort);
                    if (error === undefined) resolve(); else reject(error);
                };
                const abort = () => finish(signal?.reason);
                signal?.addEventListener('abort', abort, {once: true});
                binding.waiters.add(finish);
                if (!binding.requested) {
                    binding.requested = true;
                    void request(branch).catch(error => {
                        if (this.bindings.get(branch) === binding) this.finishBinding(branch, error);
                    });
                }
            });
        }
        signal?.throwIfAborted();
        if (this.closing || !this.accesses.has(branch)) throw Error('Branch execution access missing');
    }
    private finishBinding(branch: string, error?: unknown) {
        const binding = this.bindings.get(branch);
        this.bindings.delete(branch);
        for (const finish of binding?.waiters ?? []) finish(error);
    }
    cancelBinding(branch: string, terminal: boolean) {
        const binding = this.bindings.get(branch);
        if (!binding) return;
        const error = Error('Environment binding cancelled');
        if (terminal) {
            this.finishBinding(branch, error);
            return;
        }
        binding.cancelling++;
        for (const finish of binding.waiters) finish(error);
        return () => { binding.cancelling--; };
    }
    stopBindings() {
        this.closing = true;
        for (const active of this.active.values()) void active.abort();
        for (const branch of this.bindings.keys()) this.cancelBinding(branch, true);
    }
    private async request(access: ExecutionAccess, operation: string, command: string, extra: Record<string, unknown> = {}, accepted?: () => void, output?: (value: any) => void): Promise<any> {
        if (access.transport !== 'unix-json-lines') throw Error('Branch execution access missing or unsupported');
        const request = { ...extra, command, operation_id: operation, environment_id: access.environment_id, trace_context: carrier() };
        let parts: Uint8Array[] | undefined;
        if (typeof extra.operation === 'string') {
            const body = operationBody(extra.operation, extra.arguments as Record<string, unknown>);
            Object.assign(request, { arguments: body.metadata });
            parts = body.parts;
        }
        const socket = connect(access.address);
        // Keep socket errors handled even when the iterator is inactive.
        socket.on('error', () => {});
        try {
            await writeExecution(socket, request, parts);
            for await (const { metadata: event, body } of executionMessages(socket)) {
                switch (event.event) {
                    case 'rejected': throw Error(event.reason);
                    case 'accepted': accepted?.(); break;
                    case 'output':
                        output?.(body === undefined ? event.value : { ...event.value, bytes: body });
                        break;
                    case 'terminal':
                    case 'confirmed':
                        return { event, body };
                    default: throw Error('Unknown execution event');
                }
            }
            throw Error('Execution connection closed before terminal confirmation');
        } finally {
            socket.destroy();
        }
    }
    async simulateTool(branch: string, action: string, tool: string, args: unknown, signal?: AbortSignal) {
        await this.ensureEnvironment(branch, signal);
        const access = this.accesses.get(branch);
        if (!access) throw Error('Branch execution access missing');
        const {event} = await this.request(access, action, 'simulate_tool', {tool, arguments: args ?? {}});
        signal?.throwIfAborted();
        const value = event.simulation;
        if (!value || typeof value.op_id !== 'string' || typeof value.adapter_id !== 'string' || !Object.hasOwn(value, 'result')) {
            throw Error('Invalid Runtime simulation receipt');
        }
        return value as {op_id: string; adapter_id: string; result: unknown};
    }
    async execute(branch:string,operation:string,tool:string,args:unknown,context:unknown,signal?:AbortSignal,output?:(value:any)=>void,environmentOperation?:string){
        if(signal?.aborted)throw Error('Tool cancelled before execution');
        if (!this.accesses.has(branch) || this.closing) await this.ensureEnvironment(branch, signal);
        const access = this.accesses.get(branch);
        if (!access) throw Error('Branch execution access missing');
        const environment = access.environment_id;
        if(this.cancelling.has(environment))throw Error('Environment cancellation in progress');
        const identity=JSON.stringify([environment,operation]);
        if(this.active.has(identity))throw Error('Operation is already executing');
        const phaseStartedAt = Date.now();
        const sequence = (this.sequences.get(environment) ?? 0) + 1;
        this.sequences.set(environment, sequence);
        const requestId = `req-${sequence}`;
        const promotion = this.promotions.get(branch) ?? 0;
        const generation = this.generations.get(environment) ?? 0;
        let accept!: () => void, reject!: (error: unknown) => void;
        const accepted = new Promise<void>((resolve, fail) => { accept = resolve; reject = fail; });
        void accepted.catch(() => {});
        let cancellation: Promise<unknown> | undefined;
        let cancelHold: (() => void) | undefined;
        let terminal = false;
        let aborted = false;
        const abort = () => {
            aborted = true;
            cancelHold?.();
            if (terminal) return Promise.resolve();
            cancellation ??= accepted.then(() => this.request(access,operation,'cancel'));
            void cancellation.catch(() => {});
            return cancellation;
        };
        this.active.set(identity, {branch, abort});
        signal?.addEventListener('abort',abort,{once:true});
        try {
            const buffered: unknown[] = [];
            const onOutput = environmentOperation === 'exec' && output
                ? (value: unknown) => buffered.push(value) : output;
            const request = this.request(access,operation,'execute',{
                request_id:requestId,
                generation,
                ...(environmentOperation?{operation:environmentOperation}:{tool}), arguments:args,context,
            }, accept, onOutput);
            void request.catch(reject);
            const {event, body} = await request;
            terminal = true;
            const networkTerminal = event.effect_net_blocked ?? event.policy_deny;
            if (environmentOperation === 'exec' && networkTerminal
                && (event.effect_net_blocked || networkTerminal.domain === 'net_access')) {
                if (aborted) throw new ExecutionError('Network action cancelled', 'cancelled');
                if (!this.effectReport) throw Error('Network action requires a Control Plane decision');
                const key = JSON.stringify([branch, operation, generation]);
                const resolution = await new Promise<ActionEffectResolution>((resolve, reject) => {
                    const clear = () => {
                        this.actionEffects.delete(key);
                        cancelHold = undefined;
                    };
                    const fail = (error: unknown) => { clear(); reject(error); };
                    cancelHold = () => fail(new ExecutionError('Network action cancelled', 'cancelled'));
                    this.actionEffects.set(key, decision => { clear(); resolve(decision); });
                    void this.effectReport!({message: 'action_effect_held', branch_id: branch,
                        action_id: operation, generation, effect: networkTerminal,
                        action_net_accesses: event.action_net_accesses, action_writes: event.action_writes,
                    }).catch(fail);
                });
                if (aborted || resolution.decision === 'discard') {
                    throw new ExecutionError('Network action discarded', 'cancelled', undefined, event.action_net_accesses);
                }
                if (Object.hasOwn(resolution, 'override_output')) return resolution.override_output;
            }
            if (event.effect_write_held && (this.promotions.get(branch) ?? 0) === promotion) {
                if (aborted) throw new ExecutionError('Filesystem action cancelled', 'cancelled');
                if (!this.effectReport) throw Error('Filesystem write hold requires the Control Plane');
                await new Promise<void>((resolve, reject) => {
                    const releases = this.held.get(branch) ?? new Set<() => void>();
                    const clear = () => {
                        releases.delete(release);
                        if (!releases.size) this.held.delete(branch);
                        cancelHold = undefined;
                    };
                    const release = () => { clear(); resolve(); };
                    cancelHold = () => {
                        clear();
                        reject(new ExecutionError('Filesystem action cancelled', 'cancelled'));
                    };
                    releases.add(release);
                    this.held.set(branch, releases);
                    void this.effectReport!({message:'effect_write_held', branch_id:branch,
                        action_id:operation, rule_epoch:event.effect_write_held.rule_epoch, promotion,
                    }).catch(error => { clear(); reject(error); });
                });
            }
            if (event.effect_write_held && aborted) throw new ExecutionError('Filesystem action cancelled', 'cancelled');
            for (const value of buffered) output?.(value);
            if(event.status!=='succeeded')throw new ExecutionError(event.reason ?? event.status,event.status,event.error_category,event.action_net_accesses);
            const boundary = event.filesystem_boundary;
            const restriction = boundary && `Filesystem write outside the isolated mounts${boundary.path ? ` at ${JSON.stringify(boundary.path)}` : ''}`;
            if (environmentOperation) {
                const {value, exit_code, subcommands, subcommands_truncated, action_writes, action_writes_post_fork, action_reads, action_net_accesses} = event;
                const metrics = {
                    ...(action_writes === undefined ? {} : {action_writes}),
                    ...(action_writes_post_fork === undefined ? {} : {action_writes_post_fork}),
                    ...(action_reads === undefined ? {} : {action_reads}),
                    ...(action_net_accesses === undefined ? {} : {action_net_accesses}),
                };
                if (event.body_kind === 'file_bytes' && body !== undefined) return {value: {...value, bytes: body}, ...metrics};
                if (event.body_kind === 'json_value' && body !== undefined) return {value: JSON.parse(body.toString('utf8')), ...metrics};
                if (event.body_kind !== undefined || body !== undefined) throw Error('Invalid environment result body');
                if (exit_code !== undefined) return {
                    exit_code,
                    ...(restriction ? {policy_denial: restriction} : {}),
                    ...(subcommands !== undefined ? {subcommands} : {}),
                    ...(subcommands_truncated ? {subcommands_truncated: true} : {}),
                    ...metrics,
                };
                return {value, ...metrics};
            }
            if (event.body_kind !== 'business_output' || !body || !Number.isSafeInteger(event.stdout_length)
                || event.stdout_length < 0 || event.stdout_length > body.length) {
                throw Error('Invalid Runtime business output');
            }
            const value = JSON.parse(body.subarray(0, event.stdout_length).toString('utf8'));
            if(value?.result===undefined)throw Error('Runtime result missing');
            return value;
        } finally {
            try {
                try { if (terminal) await cancellation; }
                finally { if (terminal) await this.request(access,operation,'confirm').catch(() => {}); }
            } finally {
                signal?.removeEventListener('abort',abort);
                this.active.delete(identity);
            }
            const identityContext = context as {tool_call_id?: string} | undefined;
            this.phase?.({branch_id: branch,
                action_id: identityContext?.tool_call_id ?? operation, request_id: requestId, phase: 'runtime_request',
                started_at_ms: phaseStartedAt, ended_at_ms: Math.max(phaseStartedAt, Date.now())});
        }
    }
    operation(branch:string,toolCall:string,operation:string,args:unknown,context:unknown,signal?:AbortSignal,output?:(value:any)=>void){
        const identity=JSON.stringify([toolCall,++this.operationSequence]);
        return this.execute(branch,identity,'',args,{...(context as object),tool_call_id:toolCall},signal,output,operation);
    }
    async cancel(branch:string){
        const access=this.accesses.get(branch);
        if(!access)return;
        const environment=access.environment_id;
        const pending=this.cancelling.get(environment);
        if(pending)return pending;
        const cancellation = this.cancelEnvironment(branch, access);
        this.cancelling.set(environment,cancellation);
        try{await cancellation}finally{this.cancelling.delete(environment)}
    }
    private async cancelEnvironment(branch: string, access: ExecutionAccess){
        const environment=access.environment_id;
        // Cancellation needs admission first. Environment drain covers interrupted cancels.
        await Promise.allSettled([...this.active].map(async ([identity, active]) => {
            const [owner] = JSON.parse(identity);
            if (owner === environment || active.branch === branch) await active.abort();
        }));
        const terminal=await this.request(access,'environment-cancellation','cancel_environment');
        this.generations.set(environment,terminal.event.generation);
    }
}
