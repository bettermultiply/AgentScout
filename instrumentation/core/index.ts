export { createInterposer } from './interposer.ts';
export { createHost, type ProductDriver } from './host.ts';
export {
    READ_OPERATIONS,
    SPLIT_SEPARATOR_PATTERN,
    WRITE_OPERATIONS,
    createToolEvidenceTracker,
    formatToolActionResult,
    inferToolSemantics,
    isSplitTerminal,
    mergeReusedContent,
    parseBashCapturedState,
    validateBashSplit,
    wrapBashPrefixWithStateCapture,
    type ActionReads,
    type ActionSemantic,
    type BashSplit,
    type ToolEvidence,
    type ToolExecutionRecord,
    type ToolReuseMapping,
} from './tool-lifecycle.ts';
