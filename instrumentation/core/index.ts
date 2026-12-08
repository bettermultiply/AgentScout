export { createInterposer } from './interposer.ts';
export { createHost, type ProductDriver } from './host.ts';
export {
    READ_OPERATIONS,
    WRITE_OPERATIONS,
    createToolEvidenceTracker,
    formatToolActionResult,
    inferToolSemantics,
    mergeReusedContent,
    validateBashSplit,
    type ActionReads,
    type ActionSemantic,
    type BashSplit,
    type ToolEvidence,
    type ToolExecutionRecord,
    type ToolReuseMapping,
} from './tool-lifecycle.ts';
