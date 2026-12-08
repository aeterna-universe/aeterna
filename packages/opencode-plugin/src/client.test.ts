import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { AeternaClient } from "./client.js";
import type { SessionContext, KnowledgeSearchResult } from "./types.js";

function mockFetch(response: unknown, options: { ok?: boolean; status?: number } = {}) {
  const { ok = true, status = 200 } = options;
  return vi.fn().mockResolvedValue({
    ok,
    status,
    statusText: ok ? "OK" : "Error",
    json: () => Promise.resolve(response),
  });
}

function createClient(overrides: Partial<{ serverUrl: string; token: string }> = {}) {
  return new AeternaClient({
    project: "test-project",
    directory: "/tmp/test",
    serverUrl: overrides.serverUrl ?? "http://localhost:8080",
    token: overrides.token ?? "test-token",
    team: "test-team",
    org: "test-org",
    userId: "test-user",
  });
}

describe("AeternaClient", () => {
  const originalFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = originalFetch;
    vi.restoreAllMocks();
  });

  describe("constructor", () => {
    it("uses provided serverUrl and token", () => {
      const client = createClient({ serverUrl: "http://custom:9090", token: "custom-token" });
      expect(client).toBeDefined();
    });

    it("falls back to defaults when no config provided", () => {
      const client = new AeternaClient({
        project: "p",
        directory: "/d",
      });
      expect(client).toBeDefined();
    });
  });

  describe("sessionStart", () => {
    it("creates session on successful server response", async () => {
      const sessionResponse: SessionContext = {
        sessionId: "sess-123",
        project: "test-project",
        team: "test-team",
        org: "test-org",
        userId: "test-user",
        startedAt: "2025-01-01T00:00:00Z",
      };
      globalThis.fetch = mockFetch(sessionResponse);

      const client = createClient();
      const session = await client.sessionStart();

      expect(session.sessionId).toBe("sess-123");
      expect(session.project).toBe("test-project");
    });

    it("creates local session on server error", async () => {
      globalThis.fetch = mockFetch(
        { code: "SERVER_ERROR", message: "unavailable" },
        { ok: false, status: 500 }
      );

      const client = createClient();
      const session = await client.sessionStart();

      expect(session.sessionId).toBeDefined();
      expect(session.project).toBe("test-project");
      expect(session.team).toBe("test-team");
    });

    it("creates local session on network error", async () => {
      globalThis.fetch = vi.fn().mockRejectedValue(new Error("ECONNREFUSED"));

      const client = createClient();
      const session = await client.sessionStart();

      expect(session.sessionId).toBeDefined();
    });
  });

  describe("sessionEnd", () => {
    it("does nothing when no session exists", async () => {
      globalThis.fetch = mockFetch({});
      const client = createClient();
      await client.sessionEnd();
      expect(globalThis.fetch).not.toHaveBeenCalled();
    });

    it("flushes captures and ends session", async () => {
      const fetchMock = mockFetch({});
      globalThis.fetch = fetchMock;

      const client = createClient();
      await client.sessionStart();
      await client.sessionEnd();

      expect(client.getSessionContext()).toBeNull();
    });
  });

  describe("memoryAdd", () => {
    it("adds memory and returns entry", async () => {
      const memoryEntry: MemoryEntry = {
        id: "mem-1",
        content: "test memory",
        layer: "session",
        importance: 0.75,
        tags: ["test"],
        createdAt: "2025-01-01T00:00:00Z",
        updatedAt: "2025-01-01T00:00:00Z",
      };

      let callCount = 0;
      globalThis.fetch = vi.fn().mockImplementation(() => {
        callCount++;
        return Promise.resolve({
          ok: true,
          status: 200,
          statusText: "OK",
          json: () => Promise.resolve(
            callCount <= 2
              ? { sessionId: "s1", project: "p", startedAt: "" }
              : { memoryId: memoryEntry.id, layer: memoryEntry.layer }
          ),
        });
      });

      const client = createClient();
      await client.sessionStart();
      const result = await client.memoryAdd({ content: "test memory", layer: "session", tags: ["test"] });

      expect(result.id).toBe("mem-1");
      expect(result.content).toBe("test memory");
    });

    it("throws on server error", async () => {
      let callCount = 0;
      globalThis.fetch = vi.fn().mockImplementation(() => {
        callCount++;
        if (callCount <= 2) {
          return Promise.resolve({
            ok: true,
            json: () => Promise.resolve({ sessionId: "s1", project: "p", startedAt: "" }),
          });
        }
        return Promise.resolve({
          ok: false,
          status: 500,
          statusText: "Error",
          json: () => Promise.resolve({ code: "ERR", message: "server down" }),
        });
      });

      const client = createClient();
      await client.sessionStart();
      await expect(client.memoryAdd({ content: "fail" })).rejects.toThrow("Failed to add memory");
    });
  });

  describe("memorySearch", () => {
    it("returns search results", async () => {
      const searchResults = {
        items: [{ id: "m1", content: "test", layer: "Session", metadata: { score: 0.9 } }],
        total: 1,
      };

      let callCount = 0;
      globalThis.fetch = vi.fn().mockImplementation(() => {
        callCount++;
        return Promise.resolve({
          ok: true,
          json: () => Promise.resolve(callCount <= 2 ? { sessionId: "s1", project: "p", startedAt: "" } : searchResults),
        });
      });

      const client = createClient();
      await client.sessionStart();
      const results = await client.memorySearch({ query: "test" });

      expect(results).toHaveLength(1);
      expect(results[0].score).toBe(0.9);
    });
  });

  describe("memory API wire format", () => {
    function capture(response: unknown) {
      const calls: { url: string; headers: Record<string, string>; body: any }[] = [];
      globalThis.fetch = vi.fn().mockImplementation((url: string, init: any) => {
        calls.push({ url, headers: init.headers, body: init.body ? JSON.parse(init.body) : undefined });
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(response) });
      });
      return calls;
    }

    it("adds through /api/v1/memory/add with the project name in the body", async () => {
      const calls = capture({ memoryId: "mem-9", layer: "project" });
      const entry = await createClient().memoryAddRemote({
        content: "a fact",
        layer: "project",
        tags: ["t"],
      });
      expect(calls[0].url).toBe("http://localhost:8080/api/v1/memory/add");
      expect(calls[0].body).toMatchObject({ content: "a fact", layer: "project", projectName: "test-project" });
      expect(calls[0].body.projectId).toBeUndefined();
      expect(calls[0].body.metadata).toMatchObject({ tags: ["t"] });
      expect(calls[0].headers["X-Aeterna-Project"]).toBeUndefined();
      expect(entry.id).toBe("mem-9");
      expect(entry.content).toBe("a fact");
      expect(entry.layer).toBe("project");
    });

    it("sends the project id instead of the name when it is configured", async () => {
      const calls = capture({ memoryId: "mem-9", layer: "project" });
      const client = new AeternaClient({
        project: "test-project",
        projectId: "0b6f6d3e-project",
        directory: "/tmp/test",
        serverUrl: "http://localhost:8080",
        token: "t",
      });
      await client.memoryAddRemote({ content: "a fact", layer: "project" });
      expect(calls[0].body.projectId).toBe("0b6f6d3e-project");
      expect(calls[0].body.projectName).toBeUndefined();
    });

    it("searches through /api/v1/memory/search and maps the items", async () => {
      const calls = capture({
        items: [
          {
            id: "m1",
            content: "found",
            layer: "Project",
            metadata: { score: 0.8, tags: ["x"] },
            createdAt: 1700000000,
            updatedAt: 1700000000,
          },
        ],
        total: 1,
      });
      const results = await createClient().memorySearchRemote({ query: "q", limit: 3 });
      expect(calls[0].url).toBe("http://localhost:8080/api/v1/memory/search");
      expect(calls[0].body).toMatchObject({ query: "q", limit: 3, projectName: "test-project" });
      expect(results).toHaveLength(1);
      expect(results[0].score).toBe(0.8);
      expect(results[0].memory.id).toBe("m1");
      expect(results[0].memory.layer).toBe("project");
      expect(results[0].memory.tags).toEqual(["x"]);
      expect(results[0].memory.createdAt).toBe(new Date(1700000000 * 1000).toISOString());
    });
  });

  describe("defaults and an unresolvable project", () => {
    type Call = { url: string; body: any };
    function serverWithoutProject(calls: Call[]) {
      globalThis.fetch = vi.fn().mockImplementation((url: string, init: any) => {
        const body = init.body ? JSON.parse(init.body) : undefined;
        calls.push({ url, body });
        if (body && (body.projectName || body.projectId)) {
          return Promise.resolve({
            ok: false,
            status: 404,
            statusText: "Not Found",
            json: () => Promise.resolve({ error: "project_not_found", message: "project not found" }),
          });
        }
        if (url.endsWith("/memory/add")) {
          return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve({ memoryId: "m", layer: body.layer }) });
        }
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve({ items: [], total: 0 }) });
      });
    }

    it("adds to the user layer when no layer is given (the server has no session provider)", async () => {
      const calls: Call[] = [];
      globalThis.fetch = vi.fn().mockImplementation((url: string, init: any) => {
        calls.push({ url, body: JSON.parse(init.body) });
        return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve({ memoryId: "m", layer: "user" }) });
      });
      const entry = await createClient().memoryAdd({ content: "a fact" });
      expect(calls[0].body.layer).toBe("user");
      expect(entry.layer).toBe("user");
    });

    it("degrades to layers that need no project, with a warning, when the project is unknown", async () => {
      const calls: Call[] = [];
      serverWithoutProject(calls);
      const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
      const client = createClient();

      const entry = await client.memoryAddRemote({ content: "a fact", layer: "user" });
      expect(entry.id).toBe("m");
      expect(calls.map((c) => c.body.projectName)).toEqual(["test-project", undefined]);
      expect(warn).toHaveBeenCalledTimes(1);
      expect(String(warn.mock.calls[0][0])).toContain("test-project");

      await client.memorySearchRemote({ query: "q" });
      expect(calls[2].body.projectName).toBeUndefined();
      expect(warn).toHaveBeenCalledTimes(1);

      await expect(client.memoryAddRemote({ content: "p", layer: "project" })).rejects.toThrow(/project/);
    });

    it("does not drop a project named by id", async () => {
      const calls: Call[] = [];
      serverWithoutProject(calls);
      vi.spyOn(console, "warn").mockImplementation(() => {});
      const client = new AeternaClient({
        project: "test-project",
        projectId: "0b6f6d3e-project",
        directory: "/tmp/test",
        serverUrl: "http://localhost:8080",
        token: "t",
      });
      await expect(client.memoryAddRemote({ content: "a", layer: "user" })).rejects.toThrow(/project/);
      expect(calls).toHaveLength(1);
    });
  });

  describe("callTool", () => {
    it("posts a JSON-RPC tools/call to /mcp/message and returns the result", async () => {
      globalThis.fetch = mockFetch({ jsonrpc: "2.0", id: "1", result: { nodes: [] } });

      const client = createClient();
      const result = await client.graphQuery({ query: "postgres" });

      expect(result).toEqual({ nodes: [] });
      const [url, init] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
      expect(url).toBe("http://localhost:8080/mcp/message");
      const body = JSON.parse(init.body);
      expect(body.method).toBe("tools/call");
      expect(body.params).toEqual({
        name: "graph_query",
        arguments: { query: "postgres", limit: 10 },
      });
    });

    it("throws the JSON-RPC error of the tool", async () => {
      globalThis.fetch = mockFetch({
        jsonrpc: "2.0",
        id: "1",
        error: { code: -32602, message: "Unknown tool" },
      });

      const client = createClient();
      await expect(client.memoryPromote({ memoryId: "m1", targetLayer: "team" }))
        .rejects.toThrow(/aeterna_memory_promote failed: Unknown tool/);
    });

    it("throws when the server refuses the call", async () => {
      globalThis.fetch = mockFetch({ error: "forbidden", message: "nope" }, { ok: false, status: 403 });

      const client = createClient();
      await expect(client.getSyncStatus()).rejects.toThrow(/sync_status failed: nope/);
    });

    it("maps the plugin's arguments to the server tools' names", async () => {
      globalThis.fetch = mockFetch({ jsonrpc: "2.0", id: "1", result: {} });
      const client = createClient();
      const args = async (call: () => Promise<unknown>) => {
        (globalThis.fetch as ReturnType<typeof vi.fn>).mockClear();
        await call();
        const [, init] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
        return JSON.parse(init.body).params;
      };

      expect(await args(() => client.memoryPromote({ memoryId: "m1", targetLayer: "team", reason: "r" })))
        .toEqual({ name: "aeterna_memory_promote", arguments: { memoryId: "m1", toLayer: "team", reason: "r" } });
      expect(await args(() => client.graphPath({ sourceId: "a", targetId: "b" })))
        .toEqual({ name: "graph_path", arguments: { sourceId: "a", targetId: "b", maxHops: 5 } });
      expect(await args(() => client.hindsightQuery({ errorType: "E", messagePattern: "m" })))
        .toEqual({ name: "hindsight_query", arguments: { errorType: "E", messagePattern: "m" } });
      expect(await args(() => client.knowledgePropose({ type: "adr", title: "t", content: "c", scope: "project" })))
        .toEqual({
          name: "aeterna_knowledge_propose",
          arguments: { title: "t", description: "c", knowledgeType: "adr", layer: "project", proposedBy: "test-user" },
        });
    });
  });

  describe("knowledgeQuery", () => {
    it("returns results and caches them", async () => {
      globalThis.fetch = vi.fn().mockResolvedValue({
        ok: true,
        json: () =>
          Promise.resolve({
            items: [
              {
                id: "k1",
                content: "content",
                path: "adr/use-postgres.md",
                layer: "project",
                metadata: { type: "adr", title: "Use Postgres" },
              },
            ],
            total: 1,
          }),
      });

      const client = createClient();
      const firstCall: KnowledgeSearchResult[] = await client.knowledgeQuery({ query: "postgres", scope: "project" });
      const secondCall = await client.knowledgeQuery({ query: "postgres", scope: "project" });

      expect(firstCall).toHaveLength(1);
      expect(firstCall[0].knowledge).toMatchObject({ id: "k1", type: "adr", title: "Use Postgres", scope: "project" });
      expect(secondCall).toHaveLength(1);
      expect(globalThis.fetch).toHaveBeenCalledTimes(1);
      const [url, init] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
      expect(url).toBe("http://localhost:8080/api/v1/knowledge/query");
      expect(JSON.parse(init.body)).toEqual({ query: "postgres", limit: 10, layer: "project" });
    });

    it("returns empty array on network error with no cache", async () => {
      globalThis.fetch = vi.fn().mockRejectedValue(new Error("network"));

      const client = createClient();
      const results = await client.knowledgeQuery({ query: "anything" });

      expect(results).toEqual([]);
    });
  });

  describe("getGovernanceStatus", () => {
    it("reads GET /api/v1/govern/status", async () => {
      globalThis.fetch = mockFetch({
        config: { approvalMode: "single" },
        metrics: { pendingRequests: 3, yourPendingApprovals: 1, scope: "project" },
      });

      const client = createClient();
      const result = await client.getGovernanceStatus();

      expect(result).toMatchObject({ available: true, pendingRequests: 3, yourPendingApprovals: 1, scope: "project" });
      const [url] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
      expect(url).toBe("http://localhost:8080/api/v1/govern/status");
    });

    it("reports the refusal", async () => {
      globalThis.fetch = mockFetch(
        { error: "forbidden", message: "admin role required" },
        { ok: false, status: 403 }
      );

      const client = createClient();
      const result = await client.getGovernanceStatus();

      expect(result.available).toBe(false);
      expect(result.error).toBe("admin role required");
    });
  });

  describe("detectSignificance", () => {
    it("returns true for aeterna tools", async () => {
      const client = createClient();
      const result = await client.detectSignificance(
        { tool: "aeterna_memory_add" },
        { output: "ok" }
      );
      expect(result).toBe(true);
    });

    it("returns true for long output", async () => {
      const client = createClient();
      const result = await client.detectSignificance(
        { tool: "other" },
        { output: "x".repeat(501) }
      );
      expect(result).toBe(true);
    });

    it("returns false for non-significant operations", async () => {
      const client = createClient();
      const result = await client.detectSignificance(
        { tool: "other" },
        { output: "short" }
      );
      expect(result).toBe(false);
    });
  });

  describe("enrichToolArgs", () => {
    it("adds sessionId to args when session exists", async () => {
      globalThis.fetch = mockFetch({
        sessionId: "sess-abc",
        project: "p",
        startedAt: "",
      });

      const client = createClient();
      await client.sessionStart();

      const enriched = await client.enrichToolArgs("aeterna_memory_add", { content: "test" });
      expect(enriched.sessionId).toBe("sess-abc");
      expect(enriched.content).toBe("test");
    });
  });

  describe("setPluginConfig", () => {
    it("merges partial config", () => {
      const client = createClient();
      client.setPluginConfig({
        capture: {
          enabled: false,
          sensitivity: "low",
          autoPromote: false,
        },
      });
      expect(client).toBeDefined();
    });
  });

  describe("getSessionContext", () => {
    it("returns null before session start", () => {
      const client = createClient();
      expect(client.getSessionContext()).toBeNull();
    });

    it("returns context after session start", async () => {
      globalThis.fetch = mockFetch({
        sessionId: "sess-x",
        project: "p",
        startedAt: "2025-01-01T00:00:00Z",
      });

      const client = createClient();
      await client.sessionStart();

      const ctx = client.getSessionContext();
      expect(ctx).not.toBeNull();
      expect(ctx!.sessionId).toBe("sess-x");
    });
  });

  describe("contextAssemble", () => {
    it("calls the context_assemble tool", async () => {
      globalThis.fetch = mockFetch({ jsonrpc: "2.0", id: "1", result: { context: "c" } });

      const client = createClient();
      const result = await client.contextAssemble({ query: "test" });

      expect(result).toEqual({ context: "c" });
      const [, init] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
      expect(JSON.parse(init.body).params).toEqual({
        name: "context_assemble",
        arguments: { query: "test", tokenBudget: 8000, layers: ["project", "team"] },
      });
    });

    it("reports a server error", async () => {
      globalThis.fetch = mockFetch({ code: "ERR", message: "err" }, { ok: false, status: 500 });

      const client = createClient();
      await expect(client.contextAssemble({ query: "test" })).rejects.toThrow(/context_assemble failed/);
    });
  });

  describe("metaLoopStatus", () => {
    it("calls the meta_loop_status tool", async () => {
      globalThis.fetch = mockFetch({ jsonrpc: "2.0", id: "1", result: { phase: "idle" } });

      const client = createClient();
      expect(await client.metaLoopStatus("loop-1")).toEqual({ phase: "idle" });
      const [, init] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
      expect(JSON.parse(init.body).params).toEqual({
        name: "meta_loop_status",
        arguments: { loopId: "loop-1", includeDetails: true },
      });
    });
  });

  describe("captureToolExecution", () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    it("keeps captures for the session summary sent when the session ends", async () => {
      globalThis.fetch = mockFetch({ sessionId: "s1", startedAt: "" });

      const client = createClient();
      client.setPluginConfig({
        capture: { enabled: true, sensitivity: "medium", autoPromote: true, debounceMs: 100 },
      });
      await client.sessionStart();
      (globalThis.fetch as ReturnType<typeof vi.fn>).mockClear();

      await client.captureToolExecution({
        tool: "test_tool",
        sessionId: "s1",
        callId: "c1",
        timestamp: Date.now(),
        success: true,
      });
      await vi.advanceTimersByTimeAsync(1000);
      expect(globalThis.fetch).not.toHaveBeenCalled();

      await client.sessionEnd();
      const calls = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls;
      expect(calls).toHaveLength(1);
      expect(calls[0][0]).toBe("http://localhost:8080/api/v1/sessions/s1/end");
      expect(JSON.parse(calls[0][1].body).summary).toContain("1 tool executions");
      expect(JSON.parse(calls[0][1].body).summary).toContain("test_tool");
    });

    it("does nothing when capture is disabled", async () => {
      globalThis.fetch = mockFetch({});

      const client = createClient();
      client.setPluginConfig({
        capture: { enabled: false, sensitivity: "medium", autoPromote: false },
      });

      await client.captureToolExecution({
        tool: "test_tool",
        sessionId: "s1",
        callId: "c1",
        timestamp: Date.now(),
        success: true,
      });

      await vi.advanceTimersByTimeAsync(1000);

      expect(globalThis.fetch).not.toHaveBeenCalled();
    });
  });
});
