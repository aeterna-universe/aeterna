import { type ToolDefinition } from "@opencode-ai/plugin/tool";
import type { AeternaClient } from "../client.js";
/**
 * Graph tools. Each calls the server tool of the same name over MCP
 * (`graph_query`, `graph_neighbors`, `graph_path`) and shows its result.
 */
export declare const createGraphTools: (client: AeternaClient) => Record<string, ToolDefinition>;
//# sourceMappingURL=graph.d.ts.map