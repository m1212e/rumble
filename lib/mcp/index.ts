/**
 * `@m1212e/rumble/mcp`: helpers for the experimental MCP server (`createMcp`, see README.md).
 */

export type { ResultObject, YogaLike } from "./execute";
export {
  buildManualIndex,
  type ManualFormat,
  type ManualIndex,
  type ManualPage,
  type ManualSection,
  manualPages,
  manualTools,
  simpleManualFormat,
} from "./manual";
export { type McpToolOptions, mcpAnnotationOf, mcpTool } from "./mcpTool";
export {
  type ArgumentCoordinate,
  classificationTable,
  type DataPolicy,
  type DataPolicyOptions,
  dataPolicy,
  type FieldClass,
  type FieldCoordinate,
  REDACTED,
  type TypeClassification,
} from "./policy";
export type { ResultValue } from "./redact";
export {
  createRumbleMcp,
  type McpAppTool,
  type McpCallRecord,
  type McpScope,
  READ_ONLY,
  type RumbleMcp,
  type RumbleMcpOptions,
  type ToolContext,
  toolsFor,
} from "./server";
export { answerOf, McpRefusal, refusal } from "./toolResults";
