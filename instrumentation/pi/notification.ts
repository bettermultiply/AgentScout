// @ts-nocheck
import { readFileSync } from 'node:fs';
import { SessionTree } from './session-tree.ts';

/** Delivery is confirmed from native persisted entries, never queue acceptance. */
export class Notifications {
    constructor() { this.pending=new Map(); }
    entry(manager,id) {
        return manager.getEntries().find(e=>e.type==='custom_message'&&e.customType==='notification'&&e.details?.command_id===id&&e.details?.action_id===undefined);
    }
    async accept(session,command,enqueue) {
        if(command.notification===undefined)return;
        if(typeof command.notification!=='string'||!command.notification.trim()||!command.command_id)throw Error('Invalid notification');
        if(this.pending.has(command.command_id)||this.entry(session.sessionManager,command.command_id))return;
        this.pending.set(command.command_id,{session,command});
        try { enqueue(); }
        catch (error) { this.pending.delete(command.command_id); throw error; }
    }
    confirm(manager) {
        if(![...this.pending].some(([id,item])=>item.session.sessionManager===manager&&this.entry(manager,id)))return;
        SessionTree.persist(manager);
        const records=readFileSync(manager.getSessionFile(),'utf8').split('\n').filter(Boolean).map(JSON.parse);
        for(const [id,item] of this.pending){
            if(item.session.sessionManager!==manager)continue;
            const entry=this.entry(manager,id);
            if(entry){
                if(!records.some(e=>e.id===entry.id&&JSON.stringify(e)===JSON.stringify(entry)))throw Error(`Notification persistence unconfirmed: ${id}`);
                this.pending.delete(id);
            }
        }
    }
    drain(session) {
        try {
            this.confirm(session.sessionManager);
            const missing=[...this.pending].filter(([,item])=>item.session===session).map(([id])=>id);
            if(missing.length)throw Error(`Notification persistence unconfirmed: ${missing.join(', ')}`);
        } finally {
            for(const [id,item] of this.pending)if(item.session===session)this.pending.delete(id);
        }
    }
}
