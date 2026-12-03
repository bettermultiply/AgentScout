import test from 'node:test'
import assert from 'node:assert/strict'
import { fileURLToPath } from 'node:url'
import { dirname, resolve } from 'node:path'
import { build } from '../webui/node_modules/vite/dist/node/index.js'

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const webuiRoot = resolve(repoRoot, 'webui')

async function loadWebuiModules() {
  const virtualEntry = resolve(webuiRoot, '.test-tree-perf-entry.ts')
  const entrySource = `
    export { applyEvent, emptyRunState, foldEvents, authorityPath } from './src/fold'
    export {
      DEFAULT_TUNING,
      DEFAULT_TREE_FOLD,
      computeFoldedTreeView,
      collectFinishedNonAuthorityRoots,
      isBranchFoldable,
      pruneTreeFold,
      createTreeLayoutCache,
      layoutTree,
    } from './src/tree'
    export { buildTree } from './src/components/treeGraph'
  `
  const built = await build({
    root: webuiRoot,
    configFile: false,
    publicDir: false,
    logLevel: 'silent',
    plugins: [{
      name: 'webui-test-entry',
      resolveId(id) { if (id === virtualEntry) return virtualEntry },
      load(id) { if (id === virtualEntry) return entrySource },
    }],
    build: {
      write: false,
      minify: false,
      lib: { entry: virtualEntry, formats: ['es'], fileName: 'bundle' },
      rollupOptions: { external: [] },
    },
  })
  const outputs = (Array.isArray(built) ? built : [built]).flatMap(item => item.output)
  const chunk = outputs.find(item => item.type === 'chunk')
  assert.ok(chunk, 'expected bundled chunk from vite')
  const url = `data:text/javascript;base64,${Buffer.from(chunk.code, 'utf8').toString('base64')}`
  return import(url)
}

const mod = await loadWebuiModules()

function makeEventFactory(taskId = 'task-perf') {
  let seq = 0
  return (event, timestampMs, fields) => ({
    sequence: ++seq,
    task_id: taskId,
    timestamp_ms: timestampMs,
    event,
    ...fields,
  })
}

function assertGeometryClose(a, b, label) {
  assert.equal(a.branchId, b.branchId, `${label}: branchId`)
  assert.equal(a.pathPoints.length, b.pathPoints.length, `${label}: pathPoints.length`)
  assert.equal(a.pathDistances.length, b.pathDistances.length, `${label}: pathDistances.length`)
  assert.equal(a.trunkWidths.length, b.trunkWidths.length, `${label}: trunkWidths.length`)
  assert.equal(a.sections.length, b.sections.length, `${label}: sections.length`)
  assert.ok(Math.abs(a.x - b.x) < 1e-9, `${label}: x`)
  assert.ok(Math.abs(a.y - b.y) < 1e-9, `${label}: y`)
  assert.ok(Math.abs(a.width - b.width) < 1e-9, `${label}: width`)
  assert.ok(Math.abs(a.height - b.height) < 1e-9, `${label}: height`)
  for (let i = 0; i < a.pathPoints.length; i++) {
    assert.ok(Math.abs(a.pathPoints[i].x - b.pathPoints[i].x) < 1e-9, `${label}: point[${i}].x`)
    assert.ok(Math.abs(a.pathPoints[i].y - b.pathPoints[i].y) < 1e-9, `${label}: point[${i}].y`)
    assert.ok(Math.abs(a.pathDistances[i] - b.pathDistances[i]) < 1e-9, `${label}: dist[${i}]`)
    assert.ok(Math.abs(a.trunkWidths[i] - b.trunkWidths[i]) < 1e-9, `${label}: width[${i}]`)
  }
}

test('single-branch incremental prefix walk cache matches uncached layout and avoids O(N^2) walk recomputation', () => {
  const ev = makeEventFactory('task-incremental')
  let state = mod.emptyRunState()
  const cache = mod.createTreeLayoutCache()

  state = mod.applyEvent(state, ev('branch_created', 1000, {
    branch_id: 'root',
    parent_branch_id: null,
    chance_id: null,
    role: 'authority',
    speculation_kind: null,
    speculation_started_at_ms: null,
  }))

  let t = 1000
  const steps = 40
  for (let i = 0; i < steps; i++) {
    state = mod.applyEvent(state, ev('model_usage', t + 500, {
      branch_id: 'root',
      action_id: `m-${i}`,
      model: 'test-model',
      input_tokens: 100,
      output_tokens: 50,
      total_tokens: 150,
      cache_read_tokens: null,
      cache_write_tokens: null,
      cost: 0.001,
      started_at_ms: t,
      finished_at_ms: t + 500,
      duration_ms: 500,
    }))
    state = mod.applyEvent(state, ev('tool_finished', t + 1200, {
      branch_id: 'root',
      action_id: `t-${i}`,
      tool_name: 'read',
      status: 'succeeded',
      started_at_ms: t + 600,
      finished_at_ms: t + 1200,
      duration_ms: 600,
    }))
    t += 1500
    cache.layout(state.tasks['task-incremental'], mod.DEFAULT_TUNING)
  }

  const task = state.tasks['task-incremental']
  const cachedGeom = cache.layout(task, mod.DEFAULT_TUNING)
  const freshGeom = mod.layoutTree(task, mod.DEFAULT_TUNING)
  assertGeometryClose(cachedGeom.get('root'), freshGeom.get('root'), 'incremental-root')

  // Total calls = 2 * steps = 80, so there are 79 walk segments total.
  // With incremental prefix reuse, we should compute only 79 segments (linear), not ~3160 (quadratic).
  assert.equal(cache.stats.computedWalks, 1, 'only the first step should compute a full walk')
  assert.equal(cache.stats.incrementalWalks, steps - 1, 'subsequent appends should reuse walk prefix incrementally')
  assert.equal(cache.stats.computedWalkSegments, steps * 2 - 1, 'each walk segment should be computed exactly once')
  assert.equal(cache.stats.entries, 1)
})

test('unrelated subtrees hit branch cache without globalKey invalidation', () => {
  const ev = makeEventFactory('task-subtrees')
  let state = mod.emptyRunState()
  const cache = mod.createTreeLayoutCache()

  const addRoot = (id, startMs) => {
    state = mod.applyEvent(state, ev('branch_created', startMs, {
      branch_id: id,
      parent_branch_id: null,
      chance_id: null,
      role: id === 'root-a' ? 'authority' : 'candidate',
      speculation_kind: null,
      speculation_started_at_ms: null,
    }))
    state = mod.applyEvent(state, ev('model_usage', startMs + 500, {
      branch_id: id,
      action_id: `${id}-m0`,
      model: 'test-model',
      input_tokens: 10,
      output_tokens: 10,
      total_tokens: 20,
      cache_read_tokens: null,
      cache_write_tokens: null,
      cost: null,
      started_at_ms: startMs,
      finished_at_ms: startMs + 500,
      duration_ms: 500,
    }))
  }

  addRoot('root-a', 1000)
  addRoot('root-b', 1000)
  cache.layout(state.tasks['task-subtrees'], mod.DEFAULT_TUNING)
  const before = cache.stats.computedBranches

  // Append to root-a; root-b must remain a 100% cache hit.
  state = mod.applyEvent(state, ev('model_usage', 2500, {
    branch_id: 'root-a',
    action_id: 'root-a-m1',
    model: 'test-model',
    input_tokens: 10,
    output_tokens: 10,
    total_tokens: 20,
    cache_read_tokens: null,
    cache_write_tokens: null,
    cost: null,
    started_at_ms: 2000,
    finished_at_ms: 2500,
    duration_ms: 500,
  }))
  cache.layout(state.tasks['task-subtrees'], mod.DEFAULT_TUNING)
  assert.equal(cache.stats.computedBranches - before, 1, 'only the modified branch should be recomputed')
})

test('tree folding collapses finished subtrees and evicts cache entries', () => {
  const ev = makeEventFactory('task-fold')
  const events = []
  let t = 1000

  // Build a 6-stage authority chain: a0 -> a1 -> a2 -> a3 -> a4 -> a5
  // With 2 discarded candidate branches (and a nested grandchild) off each stage.
  for (let stage = 0; stage < 6; stage++) {
    const id = `a${stage}`
    const parentId = stage === 0 ? null : `a${stage - 1}`
    const chanceId = stage === 0 ? null : `ch-promote-${stage - 1}`
    events.push(ev('branch_created', t, {
      branch_id: id,
      parent_branch_id: parentId,
      chance_id: chanceId,
      role: stage === 0 ? 'authority' : 'candidate',
      speculation_kind: stage === 0 ? null : 'tool_execution',
      speculation_started_at_ms: stage === 0 ? null : t - 200,
    }))
    if (stage > 0) {
      events.push(ev('authority_changed', t + 50, {
        branch_id: id,
        previous_authority: parentId,
      }))
    }
    events.push(ev('model_usage', t + 400, {
      branch_id: id,
      action_id: `${id}-m0`,
      model: 'test-model',
      input_tokens: 50,
      output_tokens: 20,
      total_tokens: 70,
      cache_read_tokens: null,
      cache_write_tokens: null,
      cost: 0.001,
      started_at_ms: t + 100,
      finished_at_ms: t + 400,
      duration_ms: 300,
    }))

    // Add a discarded side subtree (parent + child = 2 branches)
    const sideChance = `ch-side-${stage}`
    events.push(ev('chance_created', t + 420, {
      chance_id: sideChance,
      branch_id: id,
      parent_branch_id: id,
      parent_chance_id: chanceId,
      operation_id: `op-side-${stage}`,
      tool_name: 'bash',
      stage: { discarded: 'match_rejected' },
      authority_state: 'arrived',
      speculation_started_at_ms: t + 410,
    }))
    const sideBranch = `d${stage}`
    events.push(ev('branch_created', t + 450, {
      branch_id: sideBranch,
      parent_branch_id: id,
      chance_id: sideChance,
      role: 'candidate',
      speculation_kind: 'tool_execution',
      speculation_started_at_ms: t + 410,
    }))
    events.push(ev('model_usage', t + 700, {
      branch_id: sideBranch,
      action_id: `${sideBranch}-m0`,
      model: 'test-model',
      input_tokens: 10,
      output_tokens: 10,
      total_tokens: 20,
      cache_read_tokens: null,
      cache_write_tokens: null,
      cost: null,
      started_at_ms: t + 460,
      finished_at_ms: t + 700,
      duration_ms: 240,
    }))
    events.push(ev('status_changed', t + 750, {
      branch_id: sideBranch,
      status: 'discarded',
      reason: 'match_rejected',
    }))

    const nestedChance = `ch-nested-${stage}`
    events.push(ev('chance_created', t + 500, {
      chance_id: nestedChance,
      branch_id: sideBranch,
      parent_branch_id: sideBranch,
      parent_chance_id: sideChance,
      operation_id: `op-nested-${stage}`,
      tool_name: 'read',
      stage: { discarded: 'ancestor_invalidated' },
      authority_state: 'unavailable',
      speculation_started_at_ms: t + 490,
    }))
    const nestedBranch = `d${stage}-child`
    events.push(ev('branch_created', t + 520, {
      branch_id: nestedBranch,
      parent_branch_id: sideBranch,
      chance_id: nestedChance,
      role: 'candidate',
      speculation_kind: 'tool_execution',
      speculation_started_at_ms: t + 490,
    }))
    events.push(ev('status_changed', t + 760, {
      branch_id: nestedBranch,
      status: 'discarded',
      reason: 'ancestor_invalidated',
    }))

    if (stage < 5) {
      const promoChance = `ch-promote-${stage}`
      events.push(ev('chance_created', t + 800, {
        chance_id: promoChance,
        branch_id: id,
        parent_branch_id: id,
        parent_chance_id: chanceId,
        operation_id: `op-promo-${stage}`,
        tool_name: 'edit',
        stage: 'running',
        authority_state: 'fetching',
        speculation_started_at_ms: t + 780,
      }))
      events.push(ev('proposal_validated', t + 950, {
        chance_id: promoChance,
        validation_id: stage + 1,
        proposal_id: `prop-${stage}`,
        validated_at_ms: t + 950,
      }))
      events.push(ev('chance_stage_changed', t + 960, {
        chance_id: promoChance,
        stage: { accepted: `prop-${stage}` },
        validation_id: stage + 1,
      }))
    }
    t += 1200
  }

  const runState = mod.foldEvents(events)
  const task = runState.tasks['task-fold']
  assert.equal(task.branchOrder.length, 18) // 6 authority + 6 discarded + 6 nested discarded

  const cache = mod.createTreeLayoutCache()
  const fullGraph = mod.buildTree(task, mod.DEFAULT_TUNING, (tk, tu, opt) => cache.layout(tk, tu, opt))
  assert.equal(fullGraph.nodes.length, 18)
  assert.equal(cache.stats.entries, 18)
  assert.equal(fullGraph.foldableFinishedCount, 6)

  // 1. Fold all finished non-authority subtrees
  const finishedRoots = mod.collectFinishedNonAuthorityRoots(task)
  assert.deepEqual(finishedRoots, ['d0', 'd1', 'd2', 'd3', 'd4', 'd5'])
  const foldedFinishedGraph = mod.buildTree(
    task,
    mod.DEFAULT_TUNING,
    (tk, tu, opt) => cache.layout(tk, tu, opt),
    fullGraph,
    { ...mod.DEFAULT_TREE_FOLD, collapsedSubtrees: finishedRoots },
  )
  assert.equal(foldedFinishedGraph.nodes.length, 6, 'only 6 authority branches remain visible')
  assert.equal(foldedFinishedGraph.hiddenBranchCount, 12)
  assert.equal(cache.stats.entries, 6, 'folded branches must be evicted from layout cache')
  const a0Node = foldedFinishedGraph.nodes.find(n => n.data.branch.branchId === 'a0')
  const sideFork = a0Node.data.childForks.find(f => f.chance?.chanceId === 'ch-side-0')
  assert.equal(sideFork.foldedCount, 2, 'Chance badge should report parent + nested child = 2 folded branches')

  // 2. Authority branch itself cannot be folded
  assert.equal(mod.isBranchFoldable(task, 'a5'), false)
  assert.equal(mod.isBranchFoldable(task, 'd5'), true)
})

test('fold.ts bounds memory by not retaining high-frequency non-call events and matches incremental applyEvent', () => {
  const ev = makeEventFactory('task-mem')
  const events = [
    ev('branch_created', 1000, {
      branch_id: 'b0',
      parent_branch_id: null,
      chance_id: null,
      role: 'authority',
      speculation_kind: null,
      speculation_started_at_ms: null,
    }),
  ]
  for (let i = 0; i < 1000; i++) {
    events.push(ev('conversation_updated', 1000 + i, { branch_id: 'b0' }))
    events.push(ev('nle_map_action', 1000 + i, {
      branch_id: 'b0',
      action_id: `a-${i}`,
      action: 'east',
      before: { chars: ['###'.repeat(30)], blstats: [0, 0] },
      after: { chars: ['###'.repeat(30)], blstats: [1, 0] },
    }))
  }
  events.push(ev('model_finished', 2500, {
    branch_id: 'b0',
    action_id: 'm1',
    status: 'failed',
  }))
  events.push(ev('model_usage', 2600, {
    branch_id: 'b0',
    action_id: 'm1',
    model: 'test-model',
    input_tokens: 10,
    output_tokens: 5,
    total_tokens: 15,
    cache_read_tokens: null,
    cache_write_tokens: null,
    cost: 0.001,
    started_at_ms: 2000,
    finished_at_ms: 2600,
    duration_ms: 600,
  }))

  const batch = mod.foldEvents(events)
  let incremental = mod.emptyRunState()
  for (const e of events) incremental = mod.applyEvent(incremental, e)

  const bBatch = batch.tasks['task-mem'].branches['b0']
  const bInc = incremental.tasks['task-mem'].branches['b0']
  assert.equal(bBatch.callEvents.length, 1, 'only call-producing events should be retained')
  assert.equal(bBatch.lastModelFinished?.status, 'failed')
  assert.deepEqual(bBatch, bInc, 'batch foldEvents must produce identical state to incremental applyEvent')
})
