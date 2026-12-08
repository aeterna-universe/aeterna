import { type ToolDefinition } from "@opencode-ai/plugin/tool";
import type { AeternaClient } from "../client.js";
/**
 * CCA tools. Each calls the server tool of the same name over MCP
 * (`context_assemble`, `note_capture`, `hindsight_query`,
 * `meta_loop_status`) and shows its result.
 */
export declare const createCcaTools: (client: AeternaClient) => Record<string, ToolDefinition>;
//# sourceMappingURL=cca.d.ts.map