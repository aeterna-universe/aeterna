import { tool } from "@opencode-ai/plugin/tool";
export const createGovernanceTools = (client) => ({
    aeterna_sync_status: tool({
        description: "Check the sync status between memory and knowledge repository",
        args: {},
        async execute(_args, _context) {
            let server;
            try {
                server = JSON.stringify(await client.getSyncStatus(), null, 2);
            }
            catch (err) {
                server = `unavailable (${err instanceof Error ? err.message : String(err)})`;
            }
            const localStatus = client.getLocalSyncStatus();
            const localSection = localStatus
                ? `\n\nLocal store:\nPending push: ${localStatus.pendingPushCount}\nLast push: ${localStatus.lastPush ? new Date(localStatus.lastPush).toLocaleString() : "never"}\nLast pull: ${localStatus.lastPull ? new Date(localStatus.lastPull).toLocaleString() : "never"}\nServer connectivity: ${localStatus.serverConnectivity ? "connected" : "offline"}\nEntry counts:\n${Object.entries(localStatus.entryCounts)
                    .sort(([left], [right]) => left.localeCompare(right))
                    .map(([key, value]) => `  - ${key}: ${value}`)
                    .join("\n")}`
                : "\n\nLocal store: not enabled";
            return `Server sync status:\n${server}${localSection}`;
        },
    }),
    aeterna_governance_status: tool({
        description: "Check governance state of your scope: pending requests and approvals (admin roles)",
        args: {},
        async execute(_args, _context) {
            const status = await client.getGovernanceStatus();
            if (!status.available) {
                return `Governance status unavailable: ${status.error ?? "unknown error"}`;
            }
            return `Governance Status${status.scope ? ` (${status.scope})` : ""}:\n\nPending requests: ${status.pendingRequests}\nAwaiting your approval: ${status.yourPendingApprovals}`;
        },
    }),
});
//# sourceMappingURL=governance.js.map