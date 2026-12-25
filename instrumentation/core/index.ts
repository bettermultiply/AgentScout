export { createInterposer } from './interposer.ts';
export { createHost, type ProductDriver } from './host.ts';
export {
    READ_OPERATIONS,
    WRITE_OPERATIONS,
    createToolEvidenceTracker,
    formatToolActionResult,
    mergeReusedContent,
    reusedToolText,
    pendingSiblingCalls,
    runTurnContinuation,
    type ActionReads,
    type ToolEvidence,
    type ToolExecutionRecord,
    type ToolReuseMapping,
    type TurnContinuationPlan,
} from './tool-lifecycle.ts';
