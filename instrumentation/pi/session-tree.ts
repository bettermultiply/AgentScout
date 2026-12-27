// @ts-nocheck
import { writeFileSync, renameSync, existsSync, mkdirSync } from 'node:fs';
import { dirname } from 'node:path';
import { randomUUID } from 'node:crypto';

export class SessionTree {
    constructor(manager, authority='authority') {
        this.manager=manager;
        this.authority=authority;
        this.tails=new Map();
        this.branches=new Map();
        this.inputs=new Map();
        this.acceptanceParents=new Map();
        this.archivedEntries=new Map();
        this.originalEntries=new Map(manager.getEntries().filter(e=>!(e.type==='custom'&&e.customType==='authority'&&e.data?.branch_id)).map(e=>[e.id,structuredClone(e)]));
        const entries=manager.getEntries(),last=entries.at(-1),marker=[...entries].reverse().find(entry=>entry.type==='custom'&&entry.customType==='authority'&&entry.data?.branch_id&&entry.data?.parentId);
        if(marker){this.authority=marker.data.branch_id;this.tails.set(this.authority,marker.data.parentId)}
        else if(last)this.tails.set(authority,last.id);
    }

    initialize(model,thinkingLevel) {
        if(this.manager.getEntries().length!==0)return;
        if(model)this.manager.appendModelChange(model.provider,model.id);
        this.manager.appendThinkingLevelChange(thinkingLevel);
        this.tails.set(this.authority,this.manager.getLeafId());
    }

    // Keep the full native index: custom and summary entries can refer off-path.
    createBranch(branchId,workspace,source=this.manager,leaf=source.getLeafId(),persist=true) {
        const identity=source.constructor.create(workspace);
        const header={...identity.getHeader(),parentSession:source.getSessionFile()};
        const manager=source.constructor.inMemory(workspace,undefined,[header,...source.getEntries()]);
        // Pi's preloaded memory sessions need a path before they can persist.
        manager.sessionFile=identity.getSessionFile();
        if(leaf)manager.branch(leaf);else manager.resetLeaf();
        manager.appendCustomEntry('authority',{branch_id:branchId,parentId:leaf??null});
        if(persist)SessionTree.persist(manager);
        if(leaf)manager.branch(leaf);else manager.resetLeaf();
        this.branches.set(branchId,{manager});
        this.tails.set(branchId,leaf);
        return manager;
    }

    static persist(manager) {
        if(manager.isPersisted()&&existsSync(manager.getSessionFile()))return;
        SessionTree.write(manager.getSessionFile(),manager.getHeader(),manager.getEntries());
        manager.persist=true;
        manager.flushed=true;
    }

    static write(file,header,entries) {
        mkdirSync(dirname(file), { recursive: true });
        const temporary=`${file}.${randomUUID()}.tmp`;
        writeFileSync(temporary,[header,...entries].map(e=>JSON.stringify(e)).join('\n')+'\n',{flag:'wx'});
        renameSync(temporary,file);
    }

    static appendPartialResults(session, queue) {
        const calls = new Set<string>(), completed = new Set<string>();
        for (const message of session.messages) {
            if (message.role === 'assistant') for (const part of message.content) {
                if (part.type === 'toolCall') calls.add(part.id);
            }
            if (message.role === 'toolResult') completed.add(message.toolCallId);
        }
        if ([...calls].some(id => !completed.has(id))) return;

        const manager = session.sessionManager;
        const deliveries = [];
        for (const item of queue) {
            const delivery = {channel:item.messages ? 'native_message' : 'notification',
                command_id:item.commandId, action_id:item.id, source_branch_id:item.source};
            const record = (message, entryId) => {
                deliveries.push(item.id === undefined ? {message, entryId} : {message, entryId, origin:'salvage', delivery});
            };
            if (item.messages) {
                const [assistant, tool] = item.messages;
                if (tool) {
                    const call = assistant.content[0];
                    if (calls.has(call.id)) {
                        let id = `ascout-${item.commandId}-${call.id}`;
                        while (calls.has(id)) id += '-';
                        call.id = tool.toolCallId = id;
                    }
                    calls.add(call.id);
                }
                for (const message of item.messages) record(message, manager.appendMessage(message));
            } else {
                const entryId = manager.appendCustomMessageEntry('notification', item.notification, false,
                    item.id === undefined ? {command_id:item.commandId} :
                        {command_id:item.commandId, action_id:item.id, ascoutDelivery:delivery});
                record(manager.buildSessionContext().messages.at(-1), entryId);
            }
        }
        SessionTree.persist(manager);
        return deliveries;
    }

    append(branchId,message) {
        const manager=this.branches.get(branchId)?.manager??this.manager;
        const tail=this.tails.get(branchId);
        if(tail)manager.branch(tail);else manager.resetLeaf();
        const id=manager.appendMessage(message);this.tails.set(branchId,id);return id;
    }
    fork(childBranchId,fromEntryId) {
        if(!this.manager.getEntry(fromEntryId))throw Error(`Entry ${fromEntryId} not found`);
        this.tails.set(childBranchId,fromEntryId);
    }
    tail(branchId) { return this.tails.get(branchId); }
    promote(branchId) {
        if(!this.tails.has(branchId))throw Error(`Branch ${branchId} has no tree tail`);
        this.authority=branchId;
    }

    accept(branchId, parent, global, replace = false) {
        if (replace) {
            if (!global || parent !== this.authority) throw Error('Replacement requires the current Authority');
            const manager = this.branches.get(branchId)?.manager;
            if (!manager) throw Error('Replacement session is missing');
            if (!this.readOnlyUntilPrompt) SessionTree.persist(manager);
            this.promote(branchId);
            return;
        }
        this.accepted ??= new Set();
        let inherited = branchId;
        const manager = this.branches.get(branchId)?.manager;
        const entries = manager?.getBranch() ?? [];
        do {
            this.accepted.add(inherited);
            const input = this.inputs.get(inherited);
            const first = input && entries.find(entry => entry.parentId === input.pairedTail);
            if (first) input.first = first.id;
            if (input) this.captureRealTail(input, input.source ?? this.branches.get(input.parent)?.manager);
            inherited = this.acceptanceParents.get(inherited);
        } while (inherited);
        if (global) {
            if (manager && !this.readOnlyUntilPrompt) SessionTree.persist(manager);
            this.promote(branchId);
        } else this.acceptanceParents.set(branchId, parent);
    }

    adoptAuthority(branchId) { this.authority=branchId; }

    context(branchId) {
        const manager=this.branches.get(branchId)?.manager??this.manager,tail=this.tail(branchId);
        if(tail)manager.branch(tail);else manager.resetLeaf();
        return manager.buildSessionContext();
    }
    assertCheckpoint(branchId,saved) {
        const manager=this.branches.get(branchId)?.manager??this.manager;
        const last=saved.at(-1), recorded=manager.buildSessionContext().messages.at(-1);
        if(JSON.stringify(recorded)!==JSON.stringify(last))throw Error(`Checkpoint tree tail is not the saved final message for branch ${branchId}`);
        return manager.getLeafId();
    }

    stop(branchId) {
        const manager = this.branches.get(branchId)?.manager;
        if (!manager) return;
        if (!this.readOnlyUntilPrompt && (branchId === this.authority || this.accepted?.has(branchId))) {
            SessionTree.persist(manager);
        }
        this.tails.set(branchId, manager.getLeafId());
        this.collectEntries(manager, this.archivedEntries, this.originalEntries);
        // Keep the native source path usable after releasing its manager.
        for (const input of this.inputs.values()) {
            if (input.source === manager || (!input.source && input.parent === branchId)) {
                input.parent ??= branchId;
                this.captureRealTail(input, manager);
                delete input.source;
            }
        }
        const input = this.inputs.get(branchId);
        if (input && !input.first) {
            input.first = manager.getBranch().find(entry => entry.parentId === input.pairedTail)?.id;
        }
        this.branches.delete(branchId);
        this.hasStoppedBranches = true;
    }

    collectEntries(manager, entries, knownEntries) {
        for (const entry of manager.getEntries()) {
            const previous = entries.get(entry.id) ?? knownEntries?.get(entry.id);
            if (previous && previous !== entry && JSON.stringify(previous) !== JSON.stringify(entry)) {
                throw Error(`Conflicting native Pi entry ID ${entry.id}`);
            }
            if (!previous) entries.set(entry.id, entry);
        }
    }

    nativePath(tail, manager) {
        const path = [], seen = new Set();
        while (tail) {
            const entry = manager ? manager.getEntry(tail) : this.archivedEntries.get(tail) ?? this.originalEntries.get(tail);
            if (!entry) break;
            if (seen.has(tail)) throw Error(`Cyclic native Pi history at ${tail}`);
            seen.add(tail);
            path.push(entry);
            tail = entry.parentId;
        }
        return path.reverse();
    }

    captureRealTail(input, source, entries) {
        if (input.realTail) return;
        let checkpoint = input.checkpoint;
        if (!checkpoint) {
            const getEntry = id => entries ? entries.get(id) : this.archivedEntries.get(id) ?? this.originalEntries.get(id);
            let entry = getEntry(input.pairedTail);
            for (let index = 0; index < input.operations.length; index++) entry = getEntry(entry?.parentId);
            checkpoint = entry?.id;
        }
        if (!checkpoint) return;
        const sourcePath = this.nativePath(source ? source.getLeafId() : this.tail(input.parent), source);
        const start = sourcePath.findIndex(entry => entry.id === checkpoint);
        if (start < 0) return;
        const found = new Set();
        for (const entry of sourcePath.slice(start + 1)) {
            if (entry.type !== 'message') continue;
            if (entry.message.role === 'assistant') break;
            const {role, toolCallId} = entry.message;
            if (role !== 'toolResult' || !input.operations.includes(toolCallId)) continue;
            if (found.has(toolCallId)) throw Error(`Duplicate result after Pi checkpoint ${checkpoint}`);
            found.add(toolCallId);
            if (found.size === input.operations.length) {
                input.realTail = entry.id;
                break;
            }
        }
    }

    resultPath(input) {
        const source = input.source ?? this.branches.get(input.parent)?.manager;
        return this.nativePath(input.realTail, source);
    }

    // Assembly may read live managers synchronously but must leave their context intact.
    settle() {
        if(this.readOnlyUntilPrompt)return;
        if(this.branches.size===0 && !this.hasStoppedBranches){
            const rawTail=this.tail(this.authority),input=this.inputs.get(this.authority);
            const tail=input?.pairedTail===rawTail?input?.realTail??rawTail:rawTail;
            if(!tail)return;
            const last=this.manager.getEntries().at(-1);
            if(last?.customType==='authority'&&last.data?.branch_id===this.authority&&last.data?.parentId===tail)return;
            this.manager.branch(tail);this.manager.appendCustomEntry('authority',{branch_id:this.authority,parentId:tail});return;
        }
        for(const input of this.inputs.values())if(input.source&&input.parent===this.authority)SessionTree.persist(input.source);
        const entries = new Map(this.originalEntries);
        for (const [id, entry] of this.archivedEntries) entries.set(id, entry);
        for(const [branchId,{manager}] of this.branches){
            if(branchId===this.authority||this.accepted?.has(branchId))SessionTree.persist(manager);
            this.tails.set(branchId,manager.getLeafId());
            this.collectEntries(manager, entries);
        }
        for(const [id,entry] of entries){
            if(entry.parentId&&!entries.has(entry.parentId))throw Error(`Missing Pi parent ${entry.parentId} for ${id}`);
            for(const field of ['targetId','firstKeptEntryId','fromId'])if(entry[field]&&entry[field]!=='root'&&!entries.has(entry[field]))throw Error(`Missing Pi ${field} ${entry[field]} for ${id}`);
            if(entry.type==='custom'&&entry.customType==='rollback-snapshot'&&entry.data?.targetId&&!entries.has(entry.data.targetId))throw Error(`Missing rollback target ${entry.data.targetId} for ${id}`);
        }
        // Keep the raw parent links for future settlements and late result matching.
        const nativeEntries = new Map(entries);
        let authorityTail=this.tail(this.authority);
        for(const branchId of this.accepted??[]){
            const input=this.inputs.get(branchId);if(!input)continue;
            const source=input.source??this.branches.get(input.parent)?.manager;
            const candidate=this.branches.get(branchId)?.manager;
            // The copied index may also contain predictions and unrelated paths.
            this.captureRealTail(input, source, nativeEntries);
            if(input.realTail&&authorityTail===input.pairedTail)authorityTail=input.realTail;
            const first=input.first ? entries.get(input.first)
                : this.nativePath(this.tail(branchId), candidate).find(entry => entry.parentId === input.pairedTail);
            if(!first)continue;
            input.first=first.id;
            if(!input.realTail)continue;
            entries.set(first.id,{...entries.get(first.id),parentId:input.realTail});
        }
        for(const entry of entries.values()){
            const path=new Set();let current=entry;
            while(current){
                if(path.has(current.id))throw Error(`Cyclic Pi history at ${current.id}`);
                path.add(current.id);current=entries.get(current.parentId);
            }
        }
        const marker={type:'custom',customType:'authority',id:randomUUID(),parentId:authorityTail,timestamp:new Date().toISOString(),data:{branch_id:this.authority,parentId:authorityTail}};
        SessionTree.write(this.manager.getSessionFile(),this.manager.getHeader(),[...entries.values(),marker]);
        this.manager=this.manager.constructor.open(this.manager.getSessionFile());
        this.originalEntries = nativeEntries;
        this.archivedEntries.clear();
        this.hasStoppedBranches = false;
    }
}
