import {connect} from 'node:net';
import { carrier } from './telemetry.ts';
import {executionMessages, operationBody, writeExecution} from './execution-wire.ts';
export type ExecutionAccess = {transport:string;address:string;environment_id:string};
type Binding = {
    requested: boolean;
    cancelling: number;
    waiters: Set<(error?: unknown) => void>;
};
export class ExecutionError extends Error {
    readonly error_category: string | undefined;
    readonly status: string;
    constructor(message: string, status: string, category?: string) {
        super(message);
        this.status = status;
        this.error_category = category;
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
    private active=new Map<string,{accepted:Promise<void>;cancel?:Promise<unknown>}>();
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
        this.accesses.delete(branch);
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
    async execute(branch:string,operation:string,tool:string,args:unknown,context:unknown,signal?:AbortSignal,output?:(value:any)=>void,environmentOperation?:string){
        if(signal?.aborted)throw Error('Tool cancelled before execution');
        if (!this.accesses.has(branch) || this.closing) await this.ensureEnvironment(branch, signal);
        const access = this.accesses.get(branch);
        if (!access) throw Error('Branch execution access missing');
        const environment = access.environment_id;
        if(this.cancelling.has(environment))throw Error('Environment cancellation in progress');
        const identity=JSON.stringify([environment,operation]);
        if(this.active.has(identity))throw Error('Operation is already executing');
        let accept!:()=>void,failAcceptance!:(error:unknown)=>void;
        const active={accepted:new Promise<void>((resolve,reject)=>{accept=resolve;failAcceptance=reject}),cancel:undefined as Promise<unknown>|undefined};
        void active.accepted.catch(()=>{});
        this.active.set(identity,active);
        const sequence=(this.sequences.get(environment)??0)+1;
        this.sequences.set(environment,sequence);
        const requestId = `req-${sequence}`;
        const phaseStartedAt = Date.now();
        const result=this.request(access,operation,'execute',{request_id:requestId,generation:this.generations.get(environment)??0,...(environmentOperation?{operation:environmentOperation}:{tool}),arguments:args,context},accept,output);
        void result.catch(failAcceptance);
        const abort=()=>{active.cancel??=active.accepted.then(()=>this.request(access,operation,'cancel'));void active.cancel.catch(()=>{})};
        signal?.addEventListener('abort',abort,{once:true});
        if(signal?.aborted)abort();
        try {
            const {event, body}=await result;
            try { await active.cancel; }
            finally { await this.request(access,operation,'confirm'); }
            if(event.status!=='succeeded')throw new ExecutionError(event.reason??event.status,event.status,event.error_category);
            if (environmentOperation) {
                const {value, exit_code, subcommands, subcommands_truncated, action_writes} = event;
                const metrics = action_writes === undefined ? {} : {action_writes};
                if (event.body_kind === 'file_bytes' && body !== undefined) return {value: {...value, bytes: body}};
                if (event.body_kind === 'json_value' && body !== undefined) return {value: JSON.parse(body.toString('utf8'))};
                if (event.body_kind !== undefined || body !== undefined) throw Error('Invalid environment result body');
                if (exit_code !== undefined) return {
                    exit_code,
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
            signal?.removeEventListener('abort',abort);this.active.delete(identity);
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
        const cancellation=this.cancelEnvironment(access);
        this.cancelling.set(environment,cancellation);
        try{await cancellation}finally{this.cancelling.delete(environment)}
    }
    private async cancelEnvironment(access:ExecutionAccess){
        const environment=access.environment_id;
        // Cancellation needs admission first. Environment drain covers interrupted cancels.
        await Promise.allSettled([...this.active].map(async([identity,active])=>{
            const [owner,operation]=JSON.parse(identity);
            if(owner===environment){
                active.cancel??=active.accepted.then(()=>this.request(access,operation,'cancel'));
                await active.cancel;
            }
        }));
        const terminal=await this.request(access,'environment-cancellation','cancel_environment');
        this.generations.set(environment,terminal.event.generation);
    }
}
