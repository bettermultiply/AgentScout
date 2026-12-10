export { createInterposer } from './interposer.ts';
export { createHost, type ProductDriver } from './host.ts';
export {
    READ_OPERATIONS,
    WRITE_OPERATIONS,
    createToolEvidenceTracker,
    formatToolActionResult,
    inferToolSemantics,
    hasErrexit,
    mergeReusedContent,
    parseBashCapturedState,
    shouldSkipSegment,
    spliceSplitSegments,
    validateSplitSegments,
    wrapBashPrefixWithStateCapture,
    type ActionReads,
    type ActionSemantic,
    type BashSplit,
    type SplitSegment,
    type ToolEvidence,
    type ToolExecutionRecord,
    type ToolReuseMapping,
} from './tool-lifecycle.ts';
