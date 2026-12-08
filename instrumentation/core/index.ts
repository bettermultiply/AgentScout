export { createInterposer } from './interposer.ts';
export { createHost, type ProductDriver } from './host.ts';
export {
    WRITE_OPERATIONS,
    createToolEvidenceTracker,
    formatToolActionResult,
    mergeReusedContent,
    validateBashSplit,
    type BashSplit,
    type ToolEvidence,
    type ToolExecutionRecord,
    type ToolReuseMapping,
} from './tool-lifecycle.ts';
