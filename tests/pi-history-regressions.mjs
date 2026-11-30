import {tempRoot, piRoot as pi} from './control-plane-fixture.mjs';
import { test } from 'node:test';
import { execFileSync } from 'node:child_process';
import assert from 'node:assert/strict';
import { rmSync, existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

function check(script) {
    const directory=tempRoot('pi-history-review-');
    try {
        execFileSync(process.execPath,['--no-warnings','--experimental-strip-types','--import',`${pi}/packages/coding-agent/src/experimental/source-resolver.ts`,'--input-type=module','-e',`
        import assert from 'node:assert/strict';
        import {SessionManager} from '${pi}/packages/coding-agent/src/core/session-manager.ts';
        import {SessionTree} from '${resolve('instrumentation/pi/session-tree.ts')}';
        const directory=process.argv[1], main=SessionManager.open(directory+'/session.jsonl');
        const call=main.appendMessage({role:'assistant',content:[{type:'toolCall',id:'op',name:'read',arguments:{}}],stopReason:'toolUse',timestamp:1});
        const tree=new SessionTree(main),parent=tree.createBranch('authority',directory,main,call);
        const result=(text,id='op')=>({role:'toolResult',toolCallId:id,toolName:'read',content:[{type:'text',text}],timestamp:2});
        ${script}
        `,directory],{encoding:'utf8',env:{...process.env,PI_CODING_AGENT_DIR:join(directory,'agent'),JITI_FS_CACHE:'false'}});
    } finally {
        rmSync(directory, {recursive:true, force:true});
    }
}

test('real result is on source checkpoint path, never a later off-path prediction with reused call ID',()=>check(`
    const real=parent.appendMessage(result('real'));
    parent.branch(call);const wrong=parent.appendMessage(result('off-path guess'));parent.branch(real);
    const candidate=tree.createBranch('candidate',directory,parent,call);
    const prediction=tree.append('candidate',result('guess'));
    tree.inputs.set('candidate',{source:parent,checkpoint:call,pairedTail:prediction,operations:['op']});
    tree.accepted=new Set(['candidate']);tree.promote('candidate');tree.settle();
    assert.equal(tree.manager.getBranch().findLast(entry=>entry.type==='message').id,real);
    assert.equal(candidate.getLeafId(),prediction);
    const next=tree.append('candidate',{role:'assistant',content:[{type:'text',text:'continue'}],stopReason:'stop'});
    tree.settle();
    assert.equal(tree.manager.getEntry(next).parentId,real);
    assert.equal(candidate.getEntry(next).parentId,prediction);
`));

test('rewiring selects candidate continuation rather than first indexed child of paired input',()=>check(`
    const candidate=tree.createBranch('candidate',directory,parent,call);
    const prediction=tree.append('candidate',result('guess'));
    const sibling=candidate.appendCustomEntry('off-path',{targetId:prediction});candidate.branch(prediction);
    const next=candidate.appendCustomEntry('continuation',{targetId:prediction});
    const real=parent.appendMessage(result('real'));
    tree.inputs.set('candidate',{source:parent,checkpoint:call,pairedTail:prediction,operations:['op']});
    tree.accepted=new Set(['candidate']);tree.promote('candidate');tree.settle();
    assert.equal(tree.manager.getEntry(next).parentId,real);
    assert.equal(tree.manager.getEntry(sibling).parentId,prediction);
`));

test('new branch opens independently at checkpoint even when copied index ends on another path',()=>check(`
    const off=parent.appendCustomEntry('off-path',{});
    const candidate=tree.createBranch('candidate',directory,parent,call);
    const reopened=SessionManager.open(candidate.getSessionFile());
    assert.deepEqual(reopened.buildSessionContext(),candidate.buildSessionContext());
    assert.ok(!reopened.getBranch().some(e=>e.id===off));
`));

test('parallel result set is bounded by checkpoint and stops before a later call with reused IDs',()=>check(`
    const candidate=tree.createBranch('candidate',directory,parent,call);
    tree.append('candidate',result('guess op'));
    const pairedTail=tree.append('candidate',result('sibling real','other'));
    const next=candidate.appendCustomEntry('after-parallel',{});
    parent.appendMessage(result('real op'));
    const realTail=parent.appendMessage(result('real other','other'));
    parent.appendMessage({role:'assistant',content:[{type:'toolCall',id:'op',name:'read',arguments:{}}],stopReason:'toolUse'});
    parent.appendMessage(result('later op'));
    tree.inputs.set('candidate',{source:parent,checkpoint:call,pairedTail,operations:['op','other']});
    tree.accepted=new Set(['candidate']);tree.promote('candidate');tree.settle();
    assert.equal(tree.manager.getEntry(next).parentId,realTail);
    tree.stop('authority');tree.settle();candidate.appendCustomEntry('later',{});tree.settle();
    assert.equal(tree.manager.getEntry(next).parentId,realTail);
`));

test('nested accepted paths rewire each exact checkpoint, retaining source managers and original checkpoints',()=>check(`
    const candidate=tree.createBranch('candidate',directory,parent,call);
    const prediction=tree.append('candidate',result('guess'));
    const childCall=tree.append('candidate',{role:'assistant',content:[{type:'toolCall',id:'nested',name:'read',arguments:{}}],stopReason:'toolUse'});
    const child=tree.createBranch('child',directory,candidate,childCall);
    const childPrediction=tree.append('child',result('nested guess','nested'));
    const next=child.appendCustomEntry('nested-continuation',{});
    const real=parent.appendMessage(result('real'));
    const nestedReal=candidate.appendMessage(result('nested real','nested'));
    tree.inputs.set('candidate',{source:parent,checkpoint:call,pairedTail:prediction,operations:['op']});
    tree.inputs.set('child',{source:candidate,checkpoint:childCall,pairedTail:childPrediction,operations:['nested']});
    tree.accepted=new Set(['candidate','child']);tree.promote('child');tree.settle();
    assert.equal(tree.manager.getEntry(childCall).parentId,real);
    assert.equal(tree.manager.getEntry(next).parentId,nestedReal);
    assert.equal(candidate.getEntry(childCall).parentId,prediction);
    assert.deepEqual(candidate.getEntry(call),parent.getEntry(call));
    tree.stop('authority');tree.stop('candidate');tree.settle();tree.settle();
    assert.equal(tree.manager.getEntry(childCall).parentId,real);
    assert.equal(tree.manager.getEntry(next).parentId,nestedReal);
`));

test('stopping sources before the first settlement preserves nested results and discarded history',()=>check(`
    const candidate=tree.createBranch('candidate',directory,parent,call,false);
    const predicted=tree.append('candidate',result('guess'));
    const nestedCall=tree.append('candidate',{role:'assistant',content:[{type:'toolCall',id:'nested',name:'read',arguments:{}}],stopReason:'toolUse'});
    const child=tree.createBranch('child',directory,candidate,nestedCall,false);
    const nestedPredicted=tree.append('child',result('nested guess','nested'));
    const next=child.appendCustomEntry('nested-continuation',{});
    const discarded=tree.createBranch('discarded',directory,parent,call,false);
    const off=discarded.appendCustomEntry('rollback-snapshot',{targetId:call});
    tree.inputs.set('candidate',{parent:'authority',source:parent,checkpoint:call,pairedTail:predicted,operations:['op']});
    tree.inputs.set('child',{parent:'candidate',checkpoint:nestedCall,pairedTail:nestedPredicted,operations:['nested']});
    tree.accept('candidate','authority',true);
    assert.ok(candidate.isPersisted());
    const real=parent.appendMessage(result('real'));
    tree.stop('authority');
    tree.stop('discarded');
    assert.equal(tree.inputs.get('candidate').source,undefined);
    assert.equal(tree.inputs.get('candidate').realTail,real);
    tree.accept('child','candidate',true);
    const nestedReal=candidate.appendMessage(result('nested real','nested'));
    tree.stop('candidate');
    assert.equal(tree.inputs.get('child').realTail,nestedReal);
    assert.equal(tree.resultPath(tree.inputs.get('child')).at(-1).id,nestedReal);
    tree.stop('child');
    assert.equal(tree.branches.size,0);
    tree.settle();
    assert.equal(tree.manager.getEntry(nestedCall).parentId,real);
    assert.equal(tree.manager.getEntry(next).parentId,nestedReal);
    assert.ok(tree.manager.getEntry(off));
    assert.ok(tree.manager.getEntry(predicted));
    assert.ok(tree.manager.getEntry(nestedPredicted));
`));

test('native Pi history preserves compaction/custom/IDs, rewires only final history, retains live sources', () => {
    const script=`
        import assert from 'node:assert/strict';
        import {existsSync} from 'node:fs';
        import {SessionManager} from '${pi}/packages/coding-agent/src/core/session-manager.ts';
        import {SessionTree} from '${resolve('instrumentation/pi/session-tree.ts')}';
        const directory=process.argv[1],file=directory+'/session.jsonl';
        const main=SessionManager.open(file),user=main.appendMessage({role:'user',content:'task',timestamp:1});
        const custom=main.appendCustomEntry('fixture',{targetId:user});
        const compact=main.appendCompaction('Earlier task summary',user,10);
        const assistant=main.appendMessage({role:'assistant',content:[{type:'toolCall',id:'op',name:'read',arguments:{}}],stopReason:'toolUse',timestamp:2});
        const tree=new SessionTree(main),parent=tree.createBranch('authority',directory,main,assistant);
        const candidate=tree.createBranch('candidate',directory,parent,assistant);
        for(const id of [user,custom,compact,assistant])assert.deepEqual(candidate.getEntry(id),parent.getEntry(id));
        const prediction=tree.append('candidate',{role:'toolResult',toolCallId:'op',toolName:'read',content:[{type:'text',text:'guess'}],timestamp:3});
        const next=tree.append('candidate',{role:'assistant',content:[{type:'text',text:'continue'}],stopReason:'stop',timestamp:4});
        const real=parent.appendMessage({role:'toolResult',toolCallId:'op',toolName:'read',content:[{type:'text',text:'real'}],timestamp:5});
        tree.inputs.set('candidate',{source:parent,checkpoint:assistant,pairedTail:prediction,operations:['op']});
        tree.accepted=new Set(['candidate']);tree.promote('candidate');tree.settle();
        let reopened=SessionManager.open(file);
        assert.equal(reopened.getEntry(next).parentId,real);
        assert.equal(candidate.getEntry(next).parentId,prediction);
        assert.ok(reopened.getEntry(prediction));assert.ok(reopened.getEntry(custom));assert.ok(reopened.getEntry(compact));
        assert.equal(reopened.buildSessionContext().messages.find(m=>m.role==='toolResult').content[0].text,'real');
        assert.ok(existsSync(candidate.getSessionFile()));
        tree.stop('authority');tree.settle();assert.ok(existsSync(parent.getSessionFile()),'Pi retains released history for checkpoint references');assert.ok(existsSync(candidate.getSessionFile()));
        candidate.appendCustomEntry('fixture-final',{targetId:next});tree.settle();
        reopened=SessionManager.open(file);assert.equal(reopened.getEntries().at(-1).parentId,candidate.getLeafId());
        const bad=candidate.getEntry(next);bad.parentId='missing-parent';
        assert.throws(()=>tree.settle());assert.ok(existsSync(candidate.getSessionFile()));
    `;
    const directory=tempRoot('pi-history-');
    try {
        execFileSync(process.execPath,['--no-warnings','--experimental-strip-types','--import',`${pi}/packages/coding-agent/src/experimental/source-resolver.ts`,'--input-type=module','-e',script,directory],{encoding:'utf8',env:{...process.env,PI_CODING_AGENT_DIR:join(directory,'agent'),JITI_FS_CACHE:'false'}});
        const entries=readFileSync(`${directory}/session.jsonl`,'utf8').trim().split('\n').map(JSON.parse);
        assert.ok(entries.some(e=>e.type==='compaction'));
        assert.ok(existsSync(`${directory}/session.jsonl`));
    } finally {
        rmSync(directory, {recursive:true, force:true});
    }
});
