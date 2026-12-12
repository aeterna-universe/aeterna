import { tool } from "@opencode-ai/plugin/tool";
const z = tool.schema;
/** A tool result as text: the server's JSON, indented. */
const show = (title, result) => `${title}\n${JSON.stringify(result, null, 2)}`;
/**
 * Graph tools. Each calls the server tool of the same name over MCP
 * (`graph_query`, `graph_neighbors`, `graph_path`) and shows its result.
 */
export const createGraphTools = (client) => ({
    aeterna_graph_query: tool({
        description: "Find nodes of the memory graph matching a query",
        args: {
            query: z.string().describe("Search query for finding nodes"),
            limit: z.number().min(1).max(100).optional()
                .describe("Max results (default: 10)"),
        },
        async execute(args, _context) {
            const result = await client.graphQuery({ query: args.query, limit: args.limit });
            return show(`Graph nodes for "${args.query}":`, result);
        },
    }),
    aeterna_graph_neighbors: tool({
        description: "Find memories directly related to a given memory",
        args: {
            nodeId: z.string().describe("Memory/node ID"),
            depth: z.number().min(1).max(5).optional()
                .describe("Traversal depth in hops (default: 1)"),
            asOf: z.string().optional()
                .describe("RFC3339 instant: only relationships valid then (default: now)"),
        },
        async execute(args, _context) {
            const result = await client.graphNeighbors({
                nodeId: args.nodeId,
                depth: args.depth,
                asOf: args.asOf,
            });
            return show(`Neighbors of ${args.nodeId}:`, result);
        },
    }),
    aeterna_graph_path: tool({
        description: "Find the shortest path between two memories in the knowledge graph",
        args: {
            sourceId: z.string().describe("Source memory/node ID"),
            targetId: z.string().describe("Target memory/node ID"),
            maxHops: z.number().min(1).max(10).optional()
                .describe("Maximum path length (default: 5)"),
            asOf: z.string().optional()
                .describe("RFC3339 instant: only relationships valid then (default: now)"),
        },
        async execute(args, _context) {
            const result = await client.graphPath({
                sourceId: args.sourceId,
                targetId: args.targetId,
                maxHops: args.maxHops,
                asOf: args.asOf,
            });
            return show(`Path ${args.sourceId} -> ${args.targetId}:`, result);
        },
    }),
});
//# sourceMappingURL=graph.js.map