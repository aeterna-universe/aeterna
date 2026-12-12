import { DEFAULT_CONFIG, DEFAULT_MEMORY_LAYER } from "./types.js";
function isoFromSeconds(seconds) {
    return seconds ? new Date(seconds * 1000).toISOString() : "";
}
function toSearchResult(item) {
    const metadata = item.metadata ?? {};
    const tags = Array.isArray(metadata.tags) ? metadata.tags : [];
    const score = typeof metadata.score === "number" ? metadata.score : 0;
    return {
        memory: {
            id: item.id,
            content: item.content,
            layer: item.layer.toLowerCase(),
            importance: item.importanceScore ?? (typeof metadata.importance === "number" ? metadata.importance : 0.5),
            tags,
            createdAt: isoFromSeconds(item.createdAt),
            updatedAt: isoFromSeconds(item.updatedAt),
            metadata,
        },
        score,
    };
}
/** Layers whose memories belong to the call's project (or its team/org). */
const PROJECT_LAYERS = ["project", "team", "org"];
function isProjectNotFound(error) {
    const body = error;
    return body.error === "project_not_found" || body.code === "project_not_found";
}
const KNOWLEDGE_TYPES = ["adr", "pattern", "policy", "reference"];
function toKnowledgeSearchResult(item) {
    const metadata = item.metadata ?? {};
    const declared = typeof metadata.type === "string" ? metadata.type.toLowerCase() : "";
    const type = KNOWLEDGE_TYPES.includes(declared)
        ? declared
        : "reference";
    const title = typeof metadata.title === "string" ? metadata.title : item.path;
    return {
        knowledge: {
            id: item.id,
            type,
            title,
            content: item.content,
            scope: item.layer,
            tags: item.tags ?? [],
            createdAt: "",
            updatedAt: "",
            status: "approved",
            metadata,
        },
        score: typeof metadata.score === "number" ? metadata.score : 1,
    };
}
/** `args` without the keys whose value is `undefined`. */
function withoutUndefined(args) {
    return Object.fromEntries(Object.entries(args).filter(([, v]) => v !== undefined));
}
export class AeternaClient {
    serverUrl;
    accessToken;
    refreshTokenValue = null;
    config;
    sessionContext = null;
    pluginConfig = DEFAULT_CONFIG;
    knowledgeCache = new Map();
    pendingCaptures = new Map();
    captureDebounceTimer = null;
    router = null;
    localManager = null;
    syncEngine = null;
    /**
     * Set when the server did not resolve the configured project name: memory
     * calls then go without a project, to the layers that need none.
     */
    projectUnresolved = false;
    constructor(config) {
        this.config = config;
        this.serverUrl =
            config.serverUrl ?? process.env.AETERNA_SERVER_URL ?? "http://localhost:8080";
        this.accessToken = config.token ?? process.env.AETERNA_TOKEN ?? "";
    }
    async request(method, path, body, options) {
        try {
            const response = await fetch(`${this.serverUrl}${path}`, {
                method,
                headers: {
                    "Content-Type": "application/json",
                    Authorization: `Bearer ${this.accessToken}`,
                    ...(this.config.team && { "X-Aeterna-Team": this.config.team }),
                    ...(this.config.org && { "X-Aeterna-Org": this.config.org }),
                    ...(this.sessionContext && {
                        "X-Aeterna-Session": this.sessionContext.sessionId,
                    }),
                },
                body: body ? JSON.stringify(body) : undefined,
                signal: options?.signal,
            });
            if (!response.ok) {
                const error = await response.json().catch(() => ({
                    code: "HTTP_ERROR",
                    message: `HTTP ${response.status}: ${response.statusText}`,
                }));
                return { ok: false, error };
            }
            const data = (await response.json());
            return { ok: true, value: data };
        }
        catch (err) {
            return {
                ok: false,
                error: {
                    code: "NETWORK_ERROR",
                    message: err instanceof Error ? err.message : "Network error",
                },
            };
        }
    }
    async sessionStart() {
        const result = await this.request("POST", "/api/v1/sessions", {
            project: this.config.project,
            directory: this.config.directory,
            team: this.config.team,
            org: this.config.org,
            userId: this.config.userId,
        });
        if (result.ok) {
            this.sessionContext = result.value;
            await this.prefetchKnowledge();
            return result.value;
        }
        this.sessionContext = {
            sessionId: crypto.randomUUID(),
            project: this.config.project,
            team: this.config.team,
            org: this.config.org,
            userId: this.config.userId,
            startedAt: new Date().toISOString(),
        };
        return this.sessionContext;
    }
    async sessionEnd() {
        if (!this.sessionContext)
            return;
        if (this.captureDebounceTimer) {
            clearTimeout(this.captureDebounceTimer);
            this.captureDebounceTimer = null;
        }
        const summary = await this.generateSessionSummary();
        this.pendingCaptures.clear();
        await this.request("POST", `/api/v1/sessions/${this.sessionContext.sessionId}/end`, {
            summary,
        });
        this.sessionContext = null;
        this.knowledgeCache.clear();
    }
    async memoryAdd(params) {
        const layer = params.layer ?? DEFAULT_MEMORY_LAYER;
        if (this.router && ["agent", "user", "session"].includes(layer)) {
            return this.router.add({ ...params, layer });
        }
        return this.memoryAddRemote({ ...params, layer });
    }
    /**
     * The project and session of memory calls, as the server's memory API
     * takes them: the configured project id, else the project name.
     */
    memoryScope(sessionId) {
        const scope = {};
        if (this.config.projectId) {
            scope.projectId = this.config.projectId;
        }
        else if (!this.projectUnresolved && this.config.project) {
            scope.projectName = this.config.project;
        }
        const session = sessionId ?? this.sessionContext?.sessionId;
        if (session) {
            scope.sessionId = session;
        }
        return scope;
    }
    /**
     * A POST to the memory API with the call's scope. When the server does
     * not resolve the configured project *name* (404 `project_not_found`:
     * unknown, or the caller holds no role on it), the client warns once and
     * continues without a project, so the layers that need none (agent,
     * user, session, tenant) keep working; a call for a layer that needs the
     * project fails. A project configured by id is never dropped.
     */
    async memoryPost(path, body, sessionId, layer, options) {
        return this.withProjectFallback(() => this.request("POST", path, { ...body, ...this.memoryScope(sessionId) }, options), layer);
    }
    /** Runs `send` (which reads the scope anew on each call) and retries it
     * once without the project when the project name did not resolve. */
    async withProjectFallback(send, layer) {
        const first = await send();
        if (first.ok || !isProjectNotFound(first.error) || this.config.projectId || this.projectUnresolved) {
            return first;
        }
        this.projectUnresolved = true;
        console.warn(`[aeterna] project "${this.config.project}" was not found or you hold no role on it; ` +
            "memory calls continue without a project (agent, user, session and tenant layers only). " +
            "Set AETERNA_PROJECT or AETERNA_PROJECT_ID to an Aeterna project you belong to.");
        if (layer && PROJECT_LAYERS.includes(layer)) {
            return first;
        }
        return send();
    }
    async memoryAddRemote(params) {
        const layer = params.layer ?? DEFAULT_MEMORY_LAYER;
        const metadata = { ...(params.metadata ?? {}) };
        if (params.tags)
            metadata.tags = params.tags;
        if (params.importance !== undefined)
            metadata.importance = params.importance;
        if (this.projectUnresolved && !this.config.projectId && PROJECT_LAYERS.includes(layer)) {
            throw new Error(`Failed to add memory: the ${layer} layer needs a project and project "${this.config.project}" was not found`);
        }
        const result = await this.memoryPost("/api/v1/memory/add", {
            content: params.content,
            layer,
            metadata,
        }, params.sessionId, layer);
        if (!result.ok) {
            throw new Error(`Failed to add memory: ${result.error.message}`);
        }
        const now = new Date().toISOString();
        return {
            id: result.value.memoryId,
            content: params.content,
            layer: (result.value.layer ?? layer).toLowerCase(),
            importance: params.importance ?? 0.5,
            tags: params.tags ?? [],
            createdAt: now,
            updatedAt: now,
            sessionId: params.sessionId ?? this.sessionContext?.sessionId,
            metadata,
        };
    }
    async memorySearch(params) {
        if (this.router) {
            return this.router.search(params);
        }
        return this.memorySearchRemote(params);
    }
    async memorySearchRemote(params) {
        const result = await this.memoryPost("/api/v1/memory/search", {
            query: params.query,
            ...(params.limit !== undefined && { limit: params.limit }),
            ...(params.threshold !== undefined && { threshold: params.threshold }),
        }, params.sessionId);
        if (!result.ok) {
            throw new Error(`Failed to search memories: ${result.error.message}`);
        }
        return (result.value.items ?? []).map(toSearchResult);
    }
    async syncPush(payload, options) {
        const result = await this.memoryPost("/api/v1/sync/push", { ...payload }, undefined, undefined, options);
        if (!result.ok) {
            throw new Error(`Sync push failed: ${result.error.message}`);
        }
        return result.value;
    }
    async syncPull(params, options) {
        const qs = new URLSearchParams();
        if (params.sinceCursor)
            qs.set("since_cursor", params.sinceCursor);
        if (params.layers)
            qs.set("layers", params.layers.join(","));
        if (params.limit)
            qs.set("limit", String(params.limit));
        const result = await this.withProjectFallback(() => {
            const scoped = new URLSearchParams(qs);
            for (const [key, value] of Object.entries(this.memoryScope())) {
                scoped.set(key, value);
            }
            return this.request("GET", `/api/v1/sync/pull?${scoped.toString()}`, undefined, options);
        });
        if (!result.ok) {
            throw new Error(`Sync pull failed: ${result.error.message}`);
        }
        return result.value;
    }
    /**
     * Call a tool of the server's MCP endpoint (`POST /mcp/message`,
     * JSON-RPC `tools/call`) and return its result. The server resolves the
     * tenant and user from the credential, as for the HTTP API.
     */
    async callTool(name, args = {}) {
        const result = await this.request("POST", "/mcp/message", {
            jsonrpc: "2.0",
            id: crypto.randomUUID(),
            method: "tools/call",
            params: { name, arguments: withoutUndefined(args) },
        });
        if (!result.ok) {
            throw new Error(`${name} failed: ${result.error.message}`);
        }
        if (result.value.error) {
            throw new Error(`${name} failed: ${result.value.error.message ?? "unknown error"}`);
        }
        return result.value.result;
    }
    async memoryPromote(params) {
        return this.callTool("aeterna_memory_promote", {
            memoryId: params.memoryId,
            toLayer: params.targetLayer,
            reason: params.reason,
        });
    }
    async knowledgeQuery(params) {
        const cacheKey = JSON.stringify(params);
        const cached = this.knowledgeCache.get(cacheKey);
        const ttl = (this.pluginConfig.knowledge.cacheTtlSeconds ?? 60) * 1000;
        if (cached && Date.now() - cached.timestamp < ttl) {
            return cached.results;
        }
        const timeout = this.pluginConfig.knowledge.timeoutMs ?? 200;
        const controller = new AbortController();
        const timeoutId = setTimeout(() => controller.abort(), timeout);
        try {
            const result = await this.request("POST", "/api/v1/knowledge/query", {
                query: params.query,
                limit: params.limit ?? 10,
                layer: params.scope,
            }, { signal: controller.signal });
            clearTimeout(timeoutId);
            if (!result.ok) {
                return cached ? cached.results : [];
            }
            const types = params.types;
            const results = (result.value.items ?? [])
                .map(toKnowledgeSearchResult)
                .filter((r) => !types || types.includes(r.knowledge.type));
            this.knowledgeCache.set(cacheKey, {
                results,
                timestamp: Date.now(),
                query: params.query,
            });
            return results;
        }
        catch {
            clearTimeout(timeoutId);
            return cached ? cached.results : [];
        }
    }
    async knowledgePropose(params) {
        return this.callTool("aeterna_knowledge_propose", {
            title: params.title,
            description: params.content,
            knowledgeType: params.type,
            layer: params.scope,
            proposedBy: this.config.userId ?? "opencode-plugin",
        });
    }
    /** The server's sync state (`sync_status` tool). */
    async getSyncStatus() {
        return this.callTool("sync_status");
    }
    /**
     * Governance status of the caller's scope (`GET /api/v1/govern/status`;
     * the server requires an admin role).
     */
    async getGovernanceStatus() {
        const result = await this.request("GET", "/api/v1/govern/status");
        if (!result.ok) {
            return {
                available: false,
                pendingRequests: 0,
                yourPendingApprovals: 0,
                error: result.error.message,
            };
        }
        return {
            available: true,
            pendingRequests: result.value.metrics?.pendingRequests ?? 0,
            yourPendingApprovals: result.value.metrics?.yourPendingApprovals ?? 0,
            scope: result.value.metrics?.scope,
            config: result.value.config,
        };
    }
    /**
     * The project the plugin works in, from its configuration and session
     * (no server call: the server has no project-context route).
     */
    getProjectContext() {
        const session = this.sessionContext;
        const team = session?.team ?? this.config.team;
        const org = session?.org ?? this.config.org;
        return {
            project: { name: session?.project ?? this.config.project, path: this.config.directory },
            ...(team ? { team: { name: team } } : {}),
            ...(org ? { org: { name: org } } : {}),
            policies: [],
            recentMemories: [],
        };
    }
    async queryRelevantKnowledge(message, options) {
        if (!this.pluginConfig.knowledge.injectionEnabled) {
            return [];
        }
        return this.knowledgeQuery({
            query: message,
            limit: options?.limit ?? this.pluginConfig.knowledge.maxItems,
            threshold: options?.threshold ?? this.pluginConfig.knowledge.threshold,
        });
    }
    async searchSessionMemories(query, options) {
        return this.memorySearch({
            query,
            layers: ["session", "working"],
            limit: options?.limit ?? 5,
            sessionId: this.sessionContext?.sessionId,
        });
    }
    /**
     * Record a tool execution for the session summary sent when the session
     * ends (kept in the plugin; the server has no capture route).
     */
    async captureToolExecution(record) {
        if (!this.pluginConfig.capture.enabled)
            return;
        this.pendingCaptures.set(record.callId, record);
    }
    async enrichToolArgs(_tool, args) {
        if (this.sessionContext) {
            args.sessionId = this.sessionContext.sessionId;
        }
        return args;
    }
    async detectSignificance(input, output) {
        const toolPatterns = [
            "aeterna_memory_add",
            "aeterna_knowledge_propose",
        ];
        if (toolPatterns.includes(input.tool)) {
            return true;
        }
        if (output.output && output.output.length > 500) {
            return true;
        }
        return false;
    }
    setPluginConfig(config) {
        this.pluginConfig = { ...this.pluginConfig, ...config };
    }
    setRouter(router) {
        this.router = router;
    }
    setLocalManager(manager) {
        this.localManager = manager;
    }
    setSyncEngine(engine) {
        this.syncEngine = engine;
    }
    getServerUrl() {
        return this.serverUrl;
    }
    getLocalSyncStatus() {
        if (!this.localManager) {
            return null;
        }
        const timestamps = this.localManager.getLastSyncTimestamps();
        return {
            pendingPushCount: this.localManager.getPendingSyncCount(),
            lastPush: timestamps.lastPush,
            lastPull: timestamps.lastPull,
            entryCounts: this.localManager.getEntryCounts(),
            serverConnectivity: this.syncEngine?.getServerConnectivity() ?? false,
        };
    }
    getSessionContext() {
        return this.sessionContext;
    }
    async prefetchKnowledge() {
        try {
            await this.knowledgeQuery({
                query: `project:${this.config.project}`,
                scope: "project",
                limit: 10,
            });
        }
        catch {
            // Prefetch failures are non-critical
        }
    }
    async generateSessionSummary() {
        const captures = Array.from(this.pendingCaptures.values());
        const successCount = captures.filter((c) => c.success).length;
        const toolsUsed = [...new Set(captures.map((c) => c.tool))];
        return `Session completed with ${captures.length} tool executions (${successCount} successful). Tools used: ${toolsUsed.join(", ") || "none"}`;
    }
    async contextAssemble(params) {
        return this.callTool("context_assemble", {
            query: params.query,
            tokenBudget: params.tokenBudget ?? 8000,
            layers: params.layers ?? ["project", "team"],
        });
    }
    async noteCapture(params) {
        return this.callTool("note_capture", {
            description: params.description,
            toolName: params.toolName,
            success: params.success,
            tags: params.tags,
        });
    }
    async hindsightQuery(params) {
        return this.callTool("hindsight_query", {
            errorType: params.errorType,
            messagePattern: params.messagePattern,
            contextPatterns: params.contextPatterns,
        });
    }
    async metaLoopStatus(loopId) {
        return this.callTool("meta_loop_status", { loopId, includeDetails: true });
    }
    async graphQuery(params) {
        return this.callTool("graph_query", { query: params.query, limit: params.limit ?? 10 });
    }
    async graphNeighbors(params) {
        return this.callTool("graph_neighbors", {
            nodeId: params.nodeId,
            depth: params.depth ?? 1,
            asOf: params.asOf,
        });
    }
    async graphPath(params) {
        return this.callTool("graph_path", {
            sourceId: params.sourceId,
            targetId: params.targetId,
            maxHops: params.maxHops ?? 5,
            asOf: params.asOf,
        });
    }
    // ---------------------------------------------------------------------------
    // Plugin auth lifecycle (task 3.2)
    // ---------------------------------------------------------------------------
    /** Current access token – useful for inspecting auth state in tests. */
    getAccessToken() {
        return this.accessToken;
    }
    /** Whether the client currently holds a dynamic refresh token. */
    hasRefreshToken() {
        return this.refreshTokenValue !== null;
    }
    /**
     * Initiate the GitHub OAuth device flow.
     *
     * Calls `POST https://github.com/login/device/code` and returns the
     * device code payload including the `user_code` and `verification_uri`
     * that must be shown to the user.
     */
    async requestDeviceCode(clientId, scope = "read:user user:email") {
        const body = new URLSearchParams({ client_id: clientId, scope });
        const resp = await fetch("https://github.com/login/device/code", {
            method: "POST",
            headers: {
                "Accept": "application/json",
                "Content-Type": "application/x-www-form-urlencoded",
            },
            body: body.toString(),
        });
        if (!resp.ok) {
            const err = await resp.json().catch(() => ({ error: "device_code_request_failed", message: `HTTP ${resp.status}` }));
            throw new Error(`Device code request failed: ${err.message ?? err.error}`);
        }
        return await resp.json();
    }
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
    async pollDeviceToken(clientId, deviceCode, interval, expiresIn, signal) {
        const grantType = "urn:ietf:params:oauth:grant-type:device_code";
        const deadline = Date.now() + expiresIn * 1000;
        let waitMs = interval * 1000;
        while (Date.now() < deadline) {
            if (signal?.aborted) {
                throw new Error("Device token polling aborted");
            }
            await new Promise((resolve) => setTimeout(resolve, waitMs));
            const resp = await fetch("https://github.com/login/oauth/access_token", {
                method: "POST",
                headers: {
                    "Accept": "application/json",
                    "Content-Type": "application/x-www-form-urlencoded",
                },
                body: new URLSearchParams({
                    client_id: clientId,
                    device_code: deviceCode,
                    grant_type: grantType,
                }).toString(),
                signal,
            });
            const data = await resp.json();
            if (data.access_token) {
                return data.access_token;
            }
            if (data.error === "authorization_pending") {
                continue;
            }
            if (data.error === "slow_down") {
                waitMs = (data.interval ?? interval + 5) * 1000;
                continue;
            }
            throw new Error(`Device token polling failed: ${data.error ?? "unknown error"}`);
        }
        throw new Error("Device code expired before user completed authorisation");
    }
    /**
     * Bootstrap Aeterna plugin credentials using a GitHub OAuth access token
     * obtained via the device flow.
     *
     * On success the client's internal access token and refresh token are
     * updated so that subsequent `request()` calls carry the new bearer token.
     */
    async bootstrapAuth(githubAccessToken) {
        const resp = await fetch(`${this.serverUrl}/api/v1/auth/plugin/bootstrap`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ provider: "github", github_access_token: githubAccessToken }),
        });
        if (!resp.ok) {
            const err = await resp.json().catch(() => ({ error: "bootstrap_failed", message: `HTTP ${resp.status}` }));
            throw new Error(`Plugin auth bootstrap failed: ${err.message ?? err.error}`);
        }
        const data = await resp.json();
        this.accessToken = data.access_token;
        this.refreshTokenValue = data.refresh_token;
        return {
            accessToken: data.access_token,
            refreshToken: data.refresh_token,
            expiresIn: data.expires_in,
            githubLogin: data.github_login,
            githubEmail: data.github_email,
        };
    }
    /**
     * Use the stored refresh token to obtain a new access token.
     *
     * Implements single-use refresh token rotation: the server consumes the
     * current refresh token and issues a new pair.
     *
     * @throws {Error} When no refresh token is stored or the server rejects it.
     */
    async refreshAuth() {
        if (!this.refreshTokenValue) {
            throw new Error("No refresh token available — sign in first");
        }
        const resp = await fetch(`${this.serverUrl}/api/v1/auth/plugin/refresh`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ refresh_token: this.refreshTokenValue }),
        });
        if (!resp.ok) {
            // Discard stale refresh token so callers know re-auth is required
            this.refreshTokenValue = null;
            const err = await resp.json().catch(() => ({ error: "refresh_failed", message: `HTTP ${resp.status}` }));
            throw new Error(`Plugin auth refresh failed: ${err.message ?? err.error}`);
        }
        const data = await resp.json();
        this.accessToken = data.access_token;
        this.refreshTokenValue = data.refresh_token;
        return {
            accessToken: data.access_token,
            refreshToken: data.refresh_token,
            expiresIn: data.expires_in,
            githubLogin: data.github_login,
            githubEmail: data.github_email,
        };
    }
    /**
     * Revoke the current refresh token on the server and clear local auth state.
     *
     * Safe to call even when no refresh token is held (no-op in that case).
     */
    async logoutAuth() {
        const tokenToRevoke = this.refreshTokenValue;
        // Clear local state first so we don't retry on network failure
        this.refreshTokenValue = null;
        this.accessToken = "";
        if (!tokenToRevoke)
            return;
        await fetch(`${this.serverUrl}/api/v1/auth/plugin/logout`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ refresh_token: tokenToRevoke }),
        }).catch(() => {
            // Logout is best-effort; local state is already cleared
        });
    }
    /**
     * Inject a token pair obtained externally (e.g. from a persisted credential
     * store or a test stub).
     */
    setAuthTokens(accessToken, refreshToken) {
        this.accessToken = accessToken;
        this.refreshTokenValue = refreshToken;
    }
}
//# sourceMappingURL=client.js.map