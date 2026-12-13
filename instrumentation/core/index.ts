export { createInterposer } from './interposer.ts';
export { createHost, type ProductDriver } from './host.ts';
export {
    READ_OPERATIONS,
    WRITE_OPERATIONS,
    createToolEvidenceTracker,
    formatToolActionResult,
    hasErrexit,
    mergeReusedContent,
    parseBashCapturedState,
    pendingSiblingCalls,
    runTurnContinuation,
    shouldSkipSegment,
    spliceSplitSegments,
    validateSplitSegments,
    wrapBashPrefixWithStateCapture,
    type ActionReads,
    type BashSplit,
    type SplitSegment,
    type ToolEvidence,
    type ToolExecutionRecord,
    type ToolReuseMapping,
    type TurnContinuationPlan,
} from './tool-lifecycle.ts';
