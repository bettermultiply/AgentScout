import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import fs from 'node:fs';
import {join} from 'node:path';
import {test} from 'node:test';
import {
  controlApi,
  fakeOpenAI,
  freePort,
  manageControl,
  nativeSessionPath,
  piRoot,
  projectRoot,
  runPath,
  spawnControl,
  tempRoot,
  testBinary,
  waitFor,
  writeModels,
  writeRuntime,
} from './control-plane-fixture.mjs';

const codingPolicyDir = join(projectRoot, 'assets/policy/coding');

const tool = (id, name, args) => ({
  tool_calls: [{
    index: 0,
    id,
    type: 'function',
    function: {name, arguments: JSON.stringify(args)},
  }],
});

const lastTool = messages => messages.findLast(message => message.role === 'tool');

function listProcessesReferencing(root) {
  const matches = [];
  for (const entry of fs.readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) continue;
    const pid = Number(entry);
    if (pid === process.pid) continue;
    try {
      const cmdline = fs.readFileSync(`/proc/${entry}/cmdline`, 'utf8').replace(/\0/g, ' ').trim();
      if (cmdline.includes(root)) matches.push({pid, cmdline});
    } catch {
      // Process exited while scanning.
    }
  }
  return matches;
}

function listLockFiles(dir, found = []) {
  if (!fs.existsSync(dir)) return found;
  for (const entry of fs.readdirSync(dir, {withFileTypes: true})) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) listLockFiles(full, found);
    else if (entry.name.endsWith('.lock')) found.push(full);
  }
  return found;
}

function prepareHandoffPolicy(root) {
  const dir = join(root, 'policy');
  fs.cpSync(codingPolicyDir, dir, {recursive: true});
  const manifest = join(dir, 'policy.yaml');
  const config = fs.readFileSync(manifest, 'utf8')
    .replaceAll('include: [{kind: model_inference, max_depth: 1}]', 'include: []')
    .replace('include: [{kind: tool, name: bash, max_depth: 1}]', 'include: [{kind: tool, name: bash, max_depth: 1}]')
    .replaceAll('baseline_enabled: true', 'baseline_enabled: false')
    .replaceAll('deepseek/deepseek-flash', 'fixture/candidate')
    .replace(/policy_model_grant:\n(?:  [^\n]+\n)+/, '')
    .replace(/^      function: verify_command\n/m, '')
    .replace(/^(      include: \[\{kind: tool, name: bash, max_depth: 1\}\].*)$/m, '$1\n      function: handoff_verify_only')
    .replaceAll('    extent:\n      max_steps:', '    extent:\n      function: extent_handoff\n      max_steps:')
    .replaceAll('    dispose:\n      history:', '    dispose:\n      function: dispose_handoff\n      history:')
    .replaceAll('max_steps: 12', 'max_steps: 4');
  fs.writeFileSync(manifest, config);

  fs.appendFileSync(join(dir, 'decisions.py'), `

def handoff_verify_only(op: ap.AdmitOp) -> bool:
    cmd = op.arguments.get('command', '')
    return cmd in ('./pytest promote', './pytest yield')

def extent_handoff() -> ap.Extent:
    return ap.Extent.CONTINUE

def dispose_handoff(
    candidates: list[ap.DisposeCandidate],
    history: ap.History,
    authority_outcome,
    authority_observations: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.PerBranch[ap.ActionReads],
    action_writes: ap.PerBranch[ap.ActionWrites],
    unchanged_overlaps: ap.PerBranch[ap.UnchangedOverlaps],
    workspace: str,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.Dispose:
    overrides = {}
    rest = []
    for entry in candidates:
        yield_write = next((item for item in entry.candidate_results if item.action_id.startswith('yield-write')), None)
        if yield_write is not None:
            overrides[entry.branch_id] = ap.Yield(
                results=[ap.DeliveredResult(id=yield_write.action_id, notification='Yielded write artifact transferred.')]
            )
        else:
            rest.append(entry)
    if rest:
        base = dispose(
            rest, history, authority_outcome, authority_observations, authority_suffix,
            action_reads, action_writes, unchanged_overlaps, workspace, policy_state, policy_config,
        )
        overrides.update(base.dispositions)
    return ap.Dispose(overrides)
`);
  return manifest;
}

test('full AScout run with FilesystemBackend, Promote, Yield, and bash hands off cleanly to standalone native Pi', {timeout: 90000}, async t => {
  const root = tempRoot('pi-handoff-');
  let fake, control;
  t.after(async () => {
    try { await control?.shutdown(); } finally {
      try { await fake?.close(); } finally { fs.rmSync(root, {recursive: true, force: true}); }
    }
  });

  const workspace = join(root, 'workspace');
  for (const dir of [workspace, join(root, 'pi'), join(root, 'tmp')]) fs.mkdirSync(dir);

  fs.writeFileSync(join(workspace, 'app.py'), 'value = 0\n');
  fs.writeFileSync(join(workspace, 'notes.txt'), 'initial note\n');
  fs.writeFileSync(join(workspace, 'pytest'), `#!/bin/sh
set -e
case "$1" in
  promote)
    for i in $(seq 1 200); do
      [ -f '${join(root, 'promote-candidate-done')}' ] && break
      sleep 0.05
    done
    sleep 0.2
    echo 'PROMOTE_REAL_OUTPUT'
    exit 0
    ;;
  promote-candidate)
    printf 'from-promoted-bash\\n' > promoted_bash.txt
    echo 'PROMOTE_CANDIDATE_BASH_OK'
    touch '${join(root, 'promote-candidate-done')}'
    exit 0
    ;;
  yield)
    for i in $(seq 1 200); do
      [ -f '${join(root, 'yield-candidate-done')}' ] && break
      sleep 0.05
    done
    sleep 0.2
    echo 'YIELD_REAL_OUTPUT'
    exit 0
    ;;
  *)
    echo "unexpected pytest arg: $1" >&2
    exit 2
    ;;
esac
`, {mode: 0o755});

  const policy = prepareHandoffPolicy(root);

  fake = await fakeOpenAI(async (messages, body) => {
    const last = lastTool(messages);
    const id = last?.tool_call_id?.split('|')[0];
    const userPrompt = messages.findLast(m => m.role === 'user')?.content ?? '';
    const promptText = typeof userPrompt === 'string' ? userPrompt : JSON.stringify(userPrompt);

    // Task 1: Promote flow
    if (promptText.includes('Task 1')) {
      if (!id) return tool('promote-verify', 'bash', {command: './pytest promote'});
      if (id === 'promote-verify' && last.content === 'All tests passed.') {
        return tool('promote-write', 'write', {path: 'app.py', content: 'value = 1\n'});
      }
      if (id === 'promote-write') {
        return tool('promote-bash', 'bash', {command: './pytest promote-candidate'});
      }
      if (id === 'promote-bash') {
        assert.match(last.content, /PROMOTE_CANDIDATE_BASH_OK/);
        return {content: 'Task 1 promoted and verified.'};
      }
      assert.fail(`Unexpected Task 1 tool id=${id} model=${body.model}`);
    }

    // Task 2: Yield flow + post-yield Authority bash
    if (promptText.includes('Task 2')) {
      const yieldVerify = messages.find(m => m.role === 'tool' && m.tool_call_id?.split('|')[0] === 'yield-verify');
      const isYieldCandidate = yieldVerify?.content === 'All tests passed.';

      if (id === 'promote-bash' || !id) {
        return tool('yield-verify', 'bash', {command: './pytest yield'});
      }
      if (id === 'yield-verify' && isYieldCandidate) {
        return tool('yield-write', 'write', {path: 'yielded.txt', content: 'from-yielded-write\n'});
      }
      if (id === 'yield-write' && isYieldCandidate) {
        return tool('unyielded-write', 'write', {path: 'unyielded_temp.txt', content: 'should-not-materialize\n'});
      }
      if (id === 'unyielded-write' && isYieldCandidate) {
        fs.writeFileSync(join(root, 'yield-candidate-done'), 'ready');
        return {content: 'Candidate finished yield staging.'};
      }
      if (id === 'yield-write' && !isYieldCandidate) {
        assert.match(yieldVerify?.content ?? '', /YIELD_REAL_OUTPUT/);
        return tool('authority-final', 'bash', {
          command: "printf 'authority-after-yield\\n' > authority_final.txt && echo AUTHORITY_FINAL_OK",
        });
      }
      if (id === 'authority-final') {
        assert.match(last.content, /AUTHORITY_FINAL_OK/);
        return {content: 'Task 2 yielded and finished.'};
      }
      assert.fail(`Unexpected Task 2 tool id=${id} model=${body.model} candidate=${isYieldCandidate} content=${last?.content}`);
    }

    assert.fail(`Unexpected prompt: ${promptText}`);
  }, {models: ['agent', 'candidate']});

  const modelFile = join(root, 'models.json');
  const runtimeFile = join(root, 'runtime.toml');
  writeModels(modelFile, fake.port, {models: ['agent', 'candidate']});
  writeRuntime(runtimeFile, {
    adapter_instance: 'handoff-fixture',
    backends: [{id: 'filesystem', type: 'filesystem', config: {passthrough_rw: [root]}}],
  });

  const api = controlApi();
  const child = spawnControl(testBinary, [
    root, piRoot, policy,
    '--web', api.address,
    '--model', 'fixture/agent',
    '--models', modelFile,
    '--thinking', 'off',
  ], {
    env: {
      ...process.env,
      TMPDIR: join(root, 'tmp'),
      PI_OFFLINE: '1',
      PI_CODING_AGENT_DIR: join(root, 'pi'),
      ASCOUT_RUNTIME_CONFIG: runtimeFile,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  control = manageControl(child, api);

  const observation = async predicate => (await api.events()).findLast(predicate);
  const wait = (predicate, label) => waitFor(async () => {
    if (fake.errors.length) throw fake.errors[0];
    if (child.exitCode !== null || child.signalCode !== null) throw Error(control.logs());
    try { return await predicate(); } catch (error) {
      if (error.cause?.code !== 'ECONNREFUSED') throw error;
    }
  }, label, 25000);

  await wait(async () => (await api.input()).ready, 'initial input ready');

  // Execute Task 1 (Promote)
  let start = (await api.events()).at(-1)?.sequence ?? 0;
  let res = await api.post('prompt', {prompt: 'Task 1: run promote verification and update app.'});
  assert.equal(res.status, 202);
  await wait(() => observation(e => e.event === 'run_status' && e.sequence > start && !e.running && e.ready), 'Task 1 completion');
  await wait(async () => (await api.input()).ready, 'Task 1 materialization');

  const promoteSettlement = await observation(e => e.event === 'settlement' && e.disposition === 'Promote' && e.hit);
  assert.ok(promoteSettlement, 'Task 1 must record a speculative Promote settlement');
  assert.equal(fs.readFileSync(join(workspace, 'app.py'), 'utf8'), 'value = 1\n');
  assert.equal(fs.readFileSync(join(workspace, 'promoted_bash.txt'), 'utf8'), 'from-promoted-bash\n');

  // Execute Task 2 (Yield)
  start = (await api.events()).at(-1)?.sequence ?? 0;
  res = await api.post('prompt', {prompt: 'Task 2: run yield verification and stage artifact.'});
  assert.equal(res.status, 202);
  await wait(() => observation(e => e.event === 'run_status' && e.sequence > start && !e.running && e.ready), 'Task 2 completion');
  await wait(async () => (await api.input()).ready, 'Task 2 materialization');

  // Gracefully shut down AScout and assert clean exit
  const [exitCode, exitSignal] = await control.shutdown();
  assert.equal(exitSignal, null, `AScout exited via signal ${exitSignal}\n${control.logs()}`);
  assert.equal(exitCode, 0, `AScout exited with code ${exitCode}\n${control.logs()}`);

  // 1. Verify materialization events and host filesystem state
  const eventsPath = runPath(root, 'events.jsonl');
  const events = fs.readFileSync(eventsPath, 'utf8').trim().split('\n').map(JSON.parse);
  const materializations = events.filter(e => e.message === 'materialization_completed');
  assert.ok(materializations.length >= 2, 'Expected materialization_completed for both tasks');
  assert.ok(materializations.every(e => e.filesystem?.confirmation?.published === true), 'All materializations must confirm published=true');
  assert.ok(events.some(e => e.disposition === 'Yield'), 'Expected Yield disposition record in events.jsonl');

  assert.equal(fs.readFileSync(join(workspace, 'app.py'), 'utf8'), 'value = 1\n');
  assert.equal(fs.readFileSync(join(workspace, 'promoted_bash.txt'), 'utf8'), 'from-promoted-bash\n');
  assert.equal(fs.readFileSync(join(workspace, 'yielded.txt'), 'utf8'), 'from-yielded-write\n');
  assert.equal(fs.readFileSync(join(workspace, 'authority_final.txt'), 'utf8'), 'authority-after-yield\n');
  assert.equal(fs.existsSync(join(workspace, 'unyielded_temp.txt')), false, 'Unyielded candidate file must not leak to host workspace');

  // 2. Verify no leftover isolation mounts, held locks, or managed processes
  const mountinfo = fs.readFileSync('/proc/self/mountinfo', 'utf8');
  const leakedMounts = mountinfo.split('\n').filter(line => line.includes(root));
  assert.deepEqual(leakedMounts, [], `Found leftover mounts referencing ${root}`);

  for (const lockFile of listLockFiles(root)) {
    execFileSync('flock', ['-n', lockFile, 'true']);
  }

  await waitFor(() => listProcessesReferencing(root).length === 0, 'managed processes exited', 5000);
  assert.deepEqual(listProcessesReferencing(root), [], 'No managed AScout processes may remain after shutdown');

  // 3. Verify session.jsonl integrity before native Pi opens it
  assert.equal(fs.existsSync(runPath(root, 'session.jsonl')), false, 'control plane must not create session.jsonl');
  const sessionPath = nativeSessionPath(root);
  const rawLines = fs.readFileSync(sessionPath, 'utf8').trim().split('\n');
  const parsed = rawLines.map(line => JSON.parse(line));
  assert.equal(parsed[0].type, 'session', 'session.jsonl must begin with a valid session header');
  const byId = new Map(parsed.slice(1).map(entry => [entry.id, entry]));
  for (const entry of parsed.slice(1)) {
    if (entry.parentId) assert.ok(byId.has(entry.parentId), `Dangling parentId ${entry.parentId} on ${entry.id}`);
  }
  assert.equal(parsed.at(-1).customType, 'authority', 'session.jsonl must end with the settled authority marker');

  // 4. Hand off directly to standalone native Pi (no AScout instrumentation) on the same workspace + session.jsonl
  const continuationScript = `
    import assert from 'node:assert/strict';
    import {mkdirSync, readFileSync} from 'node:fs';
    import {join} from 'node:path';
    import {fakeOpenAI, writeModels} from '${join(projectRoot, 'tests/control-plane-fixture.mjs')}';
    import {createAgentSession, SessionManager, ModelRuntime, resolveCliModel} from '${piRoot}/packages/coding-agent/src/index.ts';

    const [workspace, sessionPath, nativeRoot] = process.argv.slice(1);
    const agentDir = join(nativeRoot, 'agent');
    mkdirSync(agentDir, {recursive: true});

    const requests = [];
    const server = await fakeOpenAI(async (_messages, request) => {
      requests.push(request);
      const done = request.messages.some(m => m.role === 'tool' && m.tool_call_id === 'native-bash-verify');
      if (done) return {content: 'Post-AScout handoff verified.'};
      return {
        tool_calls: [{
          index: 0,
          id: 'native-bash-verify',
          type: 'function',
          function: {
            name: 'bash',
            arguments: JSON.stringify({
              command: "pwd && cat app.py promoted_bash.txt yielded.txt authority_final.txt && printf 'native-pi-bash-ok\\\\n' > post_handoff.txt && echo NATIVE_BASH_DONE",
            }),
          },
        }],
      };
    }, {models: ['agent']});

    let session;
    try {
      writeModels(join(agentDir, 'models.json'), server.port, {models: ['agent']});
      const modelRuntime = await ModelRuntime.create({
        modelsPath: join(agentDir, 'models.json'),
        authPath: join(agentDir, 'auth.json'),
      });
      const {model} = resolveCliModel({cliModel: 'fixture/agent', cliThinking: 'off', modelRuntime});
      assert.ok(model);

      const manager = SessionManager.open(sessionPath);
      ({session} = await createAgentSession({
        cwd: workspace,
        agentDir,
        sessionManager: manager,
        modelRuntime,
        model,
        thinkingLevel: 'off',
        tools: ['read', 'write', 'edit', 'bash'],
      }));

      await session.prompt('Continue after AScout exit: verify materialized files with bash and write post_handoff.txt.');

      assert.equal(requests.length, 2);
      const firstHistory = JSON.stringify(requests[0].messages);
      assert.match(firstHistory, /PROMOTE_REAL_OUTPUT/, 'Native Pi must see real Promote verification output');
      assert.doesNotMatch(firstHistory, /All tests passed\\./, 'Predicted placeholder output must not leak into settled Authority history');
      assert.match(firstHistory, /PROMOTE_CANDIDATE_BASH_OK/, 'Native Pi must see Promoted candidate bash result');
      assert.match(firstHistory, /YIELD_REAL_OUTPUT/, 'Native Pi must see real Yield verification output');
      assert.ok(
        requests[0].messages.some(m => m.role === 'tool' && m.tool_call_id === 'yield-write'),
        'Native Pi must see Yield-injected native toolCall/toolResult record'
      );
      assert.match(firstHistory, /AUTHORITY_FINAL_OK/, 'Native Pi must see post-Yield Authority bash result');
      assert.match(firstHistory, /Task 2 yielded and finished\\./);

      const bashResult = session.messages.find(m => m.role === 'toolResult' && m.toolCallId === 'native-bash-verify');
      assert.ok(bashResult && !bashResult.isError, 'Native Pi bash tool must succeed after AScout exit: ' + JSON.stringify(bashResult));
      const bashText = bashResult.content.map(c => c.text ?? '').join('\\n');
      assert.match(bashText, /value = 1/);
      assert.match(bashText, /from-promoted-bash/);
      assert.match(bashText, /from-yielded-write/);
      assert.match(bashText, /authority-after-yield/);
      assert.match(bashText, /NATIVE_BASH_DONE/);

      assert.equal(readFileSync(join(workspace, 'post_handoff.txt'), 'utf8'), 'native-pi-bash-ok\\n');

      await session.abort();
      await session.waitForIdle();

      const reloaded = SessionManager.open(sessionPath).buildSessionContext().messages;
      assert.ok(reloaded.some(m => m.role === 'toolResult' && m.toolCallId === 'native-bash-verify' && !m.isError));
      assert.ok(reloaded.some(m => m.role === 'assistant' && m.content.some(p => p.text === 'Post-AScout handoff verified.')));
    } finally {
      await session?.abort();
      session?.dispose();
      await server.close();
    }
  `;

  const nativeRoot = join(root, 'native-pi');
  const nativeHome = join(nativeRoot, 'home');
  fs.mkdirSync(nativeHome, {recursive: true});
  execFileSync(process.execPath, [
    '--no-warnings',
    '--experimental-strip-types',
    '--import', `${piRoot}/packages/coding-agent/src/experimental/source-resolver.ts`,
    '--input-type=module',
    '-e', continuationScript,
    workspace, sessionPath, nativeRoot,
  ], {
    encoding: 'utf8',
    timeout: 30000,
    env: {
      ...process.env,
      HOME: nativeHome,
      TMPDIR: join(root, 'tmp'),
      PI_OFFLINE: '1',
      PI_CODING_AGENT_DIR: join(nativeRoot, 'agent'),
      JITI_FS_CACHE: 'false',
    },
  });

  assert.equal(fs.readFileSync(join(workspace, 'post_handoff.txt'), 'utf8'), 'native-pi-bash-ok\n');
});
