## Why

The OpenCode plug-in called routes and MCP tools the server does not serve: `aeterna_memory_get` (no `GET /api/v1/memory/{id}`), a proposal-permission check, promotion flagging, governance-notification polling and a final capture flush. Each call failed with `404` or `405`, and the hooks that depended on them silently did nothing. The plug-in now calls only what the server serves, and a server test (`plugin_client_routes_and_tools_exist_on_the_server`) fails when the plug-in names a route or tool the server lacks. The `opencode-integration` spec still describes the removed behaviour.

## What Changes

- Remove `aeterna_memory_get` from the registered tools.
- `tool.execute.before` adds the session id to Aeterna tool arguments; it no longer pre-checks proposal permission (the server authorises the call).
- `tool.execute.after` records the execution; it no longer flags executions for promotion.
- `permission.ask` allows Aeterna tools: the server is the authority and refuses what the caller may not do.
- Session start no longer subscribes to governance notifications; session end sends the session summary and does not promote memories.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `opencode-integration`: Tool Registration, Tool Execute Before Hook, Tool Execute After Hook, Permission Hook, Event Hook.

## Impact

- Code: `packages/opencode-plugin/src` (already changed), `cli/tests/server_runtime_test.rs` (drift test).
- No server API change.
