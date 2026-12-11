import { tool } from "@opencode-ai/plugin/tool";
const z = tool.schema;
/** A tool result as text: the server's JSON, indented. */
const show = (title, result) => `${title}\n${JSON.stringify(result, null, 2)}`;
/**
 * CCA tools. Each calls the server tool of the same name over MCP
 * (`context_assemble`, `note_capture`, `hindsight_query`,
 * `meta_loop_status`) and shows its result.
 */
export const createCcaTools = (client) => ({
    aeterna_context_assemble: tool({
        description: "Assemble hierarchical context from memory layers using CCA Context Architect",
        args: {
            query: z.string().describe("Query or topic for context assembly"),
            tokenBudget: z.number().min(100).max(32000).optional()
                .describe("Token budget (default: 8000)"),
            layers: z.array(z.enum(["agent", "user", "session", "project", "team", "org", "tenant"])).optional()
                .describe("Memory layers to include (default: project, team)"),
        },
        async execute(args, _context) {
            const result = await client.contextAssemble({
                query: args.query,
                tokenBudget: args.tokenBudget,
                layers: args.layers,
            });
            return show("Assembled context:", result);
        },
    }),
    aeterna_note_capture: tool({
        description: "Capture a trajectory event for note distillation by Note-Taking Agent",
        args: {
            description: z.string().describe("Event description (tool used, error, decision, etc.)"),
            toolName: z.string().optional()
                .describe("Name of the tool involved"),
            success: z.boolean().optional()
                .describe("Whether the action succeeded (default: true)"),
            tags: z.array(z.string()).optional()
                .describe("Tags for categorization"),
        },
        async execute(args, _context) {
            const result = await client.noteCapture({
                description: args.description,
                toolName: args.toolName,
                success: args.success ?? true,
                tags: args.tags,
            });
            return show("Trajectory event captured:", result);
        },
    }),
    aeterna_hindsight_query: tool({
        description: "Find error resolution patterns from hindsight learning",
        args: {
            errorType: z.string().describe("Error type (e.g., 'TypeError', 'CompileError')"),
            messagePattern: z.string().describe("Error message or pattern to match"),
            contextPatterns: z.array(z.string()).optional()
                .describe("Context patterns (file types, frameworks, ...)"),
        },
        async execute(args, _context) {
            const result = await client.hindsightQuery({
                errorType: args.errorType,
                messagePattern: args.messagePattern,
                contextPatterns: args.contextPatterns,
            });
            return show("Hindsight matches:", result);
        },
    }),
    aeterna_meta_loop_status: tool({
        description: "Get status of meta-agent build-test-improve loops",
        args: {
            loopId: z.string().optional()
                .describe("Specific loop ID (default: the current loop)"),
        },
        async execute(args, _context) {
            const result = await client.metaLoopStatus(args.loopId);
            return show("Meta-loop status:", result);
        },
    }),
});
//# sourceMappingURL=cca.js.map