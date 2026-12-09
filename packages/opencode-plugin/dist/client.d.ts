import type { PluginAuthTokens, DeviceCodeResponse, AeternaClientConfig, MemoryEntry, MemoryAddParams, MemorySearchParams, MemorySearchResult, MemoryPromoteParams, KnowledgeQueryParams, KnowledgeSearchResult, KnowledgeProposeParams, GovernanceStatus, SessionContext, ToolExecutionRecord, ProjectContext, PluginConfig, ContextAssembleParams, NoteCaptureParams, HindsightQueryParams, GraphQueryParams, GraphNeighborsParams, GraphPathParams, SyncPullParams, SyncPullResponse, SyncPushPayload, SyncPushResponse } from "./types.js";
import type { MemoryRouter } from "./local/router.js";
import type { LocalMemoryManager } from "./local/manager.js";
import type { SyncEngine } from "./local/sync.js";
export declare class AeternaClient {
    private readonly serverUrl;
    private accessToken;
    private refreshTokenValue;
    private readonly config;
    private sessionContext;
    private pluginConfig;
    private knowledgeCache;
    private pendingCaptures;
    private captureDebounceTimer;
    private router;
    private localManager;
    private syncEngine;
    /**
     * Set when the server did not resolve the configured project name: memory
     * calls then go without a project, to the layers that need none.
     */
    private projectUnresolved;
    constructor(config: AeternaClientConfig);
    private request;
    sessionStart(): Promise<SessionContext>;
    sessionEnd(): Promise<void>;
    memoryAdd(params: MemoryAddParams): Promise<MemoryEntry>;
    /**
     * The project and session of memory calls, as the server's memory API
     * takes them: the configured project id, else the project name.
     */
    private memoryScope;
    /**
     * A POST to the memory API with the call's scope. When the server does
     * not resolve the configured project *name* (404 `project_not_found`:
     * unknown, or the caller holds no role on it), the client warns once and
     * continues without a project, so the layers that need none (agent,
     * user, session, tenant) keep working; a call for a layer that needs the
     * project fails. A project configured by id is never dropped.
     */
    private memoryPost;
    /** Runs `send` (which reads the scope anew on each call) and retries it
     * once without the project when the project name did not resolve. */
    private withProjectFallback;
    memoryAddRemote(params: MemoryAddParams): Promise<MemoryEntry>;
    memorySearch(params: MemorySearchParams): Promise<MemorySearchResult[]>;
    memorySearchRemote(params: MemorySearchParams): Promise<MemorySearchResult[]>;
    syncPush(payload: SyncPushPayload, options?: {
        signal?: AbortSignal;
    }): Promise<SyncPushResponse>;
    syncPull(params: SyncPullParams, options?: {
        signal?: AbortSignal;
    }): Promise<SyncPullResponse>;
    /**
     * Call a tool of the server's MCP endpoint (`POST /mcp/message`,
     * JSON-RPC `tools/call`) and return its result. The server resolves the
     * tenant and user from the credential, as for the HTTP API.
     */
    callTool<T = unknown>(name: string, args?: Record<string, unknown>): Promise<T>;
    memoryPromote(params: MemoryPromoteParams): Promise<unknown>;
    knowledgeQuery(params: KnowledgeQueryParams): Promise<KnowledgeSearchResult[]>;
    knowledgePropose(params: KnowledgeProposeParams): Promise<unknown>;
    /** The server's sync state (`sync_status` tool). */
    getSyncStatus(): Promise<unknown>;
    /**
     * Governance status of the caller's scope (`GET /api/v1/govern/status`;
     * the server requires an admin role).
     */
    getGovernanceStatus(): Promise<GovernanceStatus>;
    /**
     * The project the plugin works in, from its configuration and session
     * (no server call: the server has no project-context route).
     */
    getProjectContext(): ProjectContext;
    queryRelevantKnowledge(message: string, options?: {
        limit?: number;
        threshold?: number;
    }): Promise<KnowledgeSearchResult[]>;
    searchSessionMemories(query: string, options?: {
        limit?: number;
    }): Promise<MemorySearchResult[]>;
    /**
     * Record a tool execution for the session summary sent when the session
     * ends (kept in the plugin; the server has no capture route).
     */
    captureToolExecution(record: ToolExecutionRecord): Promise<void>;
    enrichToolArgs(_tool: string, args: Record<string, unknown>): Promise<Record<string, unknown>>;
    detectSignificance(input: {
        tool: string;
    }, output: {
        output?: string;
    }): Promise<boolean>;
    setPluginConfig(config: Partial<PluginConfig>): void;
    setRouter(router: MemoryRouter): void;
    setLocalManager(manager: LocalMemoryManager): void;
    setSyncEngine(engine: SyncEngine): void;
    getServerUrl(): string;
    getLocalSyncStatus(): {
        pendingPushCount: number;
        lastPush: number | null;
        lastPull: number | null;
        entryCounts: Record<string, number>;
        serverConnectivity: boolean;
    } | null;
    getSessionContext(): SessionContext | null;
    private prefetchKnowledge;
    private generateSessionSummary;
    contextAssemble(params: ContextAssembleParams): Promise<unknown>;
    noteCapture(params: NoteCaptureParams): Promise<unknown>;
    hindsightQuery(params: HindsightQueryParams): Promise<unknown>;
    metaLoopStatus(loopId?: string): Promise<unknown>;
    graphQuery(params: GraphQueryParams): Promise<unknown>;
    graphNeighbors(params: GraphNeighborsParams): Promise<unknown>;
    graphPath(params: GraphPathParams): Promise<unknown>;
    /** Current access token – useful for inspecting auth state in tests. */
    getAccessToken(): string;
    /** Whether the client currently holds a dynamic refresh token. */
    hasRefreshToken(): boolean;
    /**
     * Initiate the GitHub OAuth device flow.
     *
     * Calls `POST https://github.com/login/device/code` and returns the
     * device code payload including the `user_code` and `verification_uri`
     * that must be shown to the user.
     */
    requestDeviceCode(clientId: string, scope?: string): Promise<DeviceCodeResponse>;
    /**
     * Poll GitHub for an OAuth access token using the device code.
     *
     * Polls `POST https://github.com/login/oauth/access_token` at the
     * interval specified in the device-code response until the user
     * completes authorisation, the code expires, or an unrecoverable error
     * occurs.
     *
     * @returns The GitHub OAuth access token string.
     */
    pollDeviceToken(clientId: string, deviceCode: string, interval: number, expiresIn: number, signal?: AbortSignal): Promise<string>;
    /**
     * Bootstrap Aeterna plugin credentials using a GitHub OAuth access token
     * obtained via the device flow.
     *
     * On success the client's internal access token and refresh token are
     * updated so that subsequent `request()` calls carry the new bearer token.
     */
    bootstrapAuth(githubAccessToken: string): Promise<PluginAuthTokens>;
    /**
     * Use the stored refresh token to obtain a new access token.
     *
     * Implements single-use refresh token rotation: the server consumes the
     * current refresh token and issues a new pair.
     *
     * @throws {Error} When no refresh token is stored or the server rejects it.
     */
    refreshAuth(): Promise<PluginAuthTokens>;
    /**
     * Revoke the current refresh token on the server and clear local auth state.
     *
     * Safe to call even when no refresh token is held (no-op in that case).
     */
    logoutAuth(): Promise<void>;
    /**
     * Inject a token pair obtained externally (e.g. from a persisted credential
     * store or a test stub).
     */
    setAuthTokens(accessToken: string, refreshToken: string): void;
}
//# sourceMappingURL=client.d.ts.map