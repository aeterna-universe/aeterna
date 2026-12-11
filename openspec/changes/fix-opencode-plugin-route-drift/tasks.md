## 1. Plug-in

- [x] 1.1 Route every client method to a served HTTP route or MCP tool (`packages/opencode-plugin/src/client.ts`).
- [x] 1.2 Remove `aeterna_memory_get`, the permission pre-check, promotion flagging, governance polling and the final capture flush.
- [x] 1.3 Rebuild `dist/`.

## 2. Tests

- [x] 2.1 Server test `plugin_client_routes_and_tools_exist_on_the_server` fails when the plug-in names a route or tool the server lacks.
- [x] 2.2 Plug-in vitest suite and `tsc --noEmit` pass.
