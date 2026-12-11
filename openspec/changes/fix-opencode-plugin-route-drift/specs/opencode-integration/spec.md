## MODIFIED Requirements

### Requirement: Tool Registration

The system SHALL register the supported Aeterna tools as OpenCode tools using the `tool()` helper from `@opencode-ai/plugin/tool`. Every tool SHALL call an HTTP route or MCP tool the server serves.

#### Scenario: Registered tools
- **WHEN** the plugin registers its tools
- **THEN** it SHALL register exactly these tools, and no `aeterna_memory_get`:

| Tool Name | Description |
|-----------|-------------|
| `aeterna_memory_add` | Add memory entry with content, layer, tags, importance |
| `aeterna_memory_search` | Search memories with semantic similarity |
| `aeterna_memory_promote` | Promote memory to higher layer |
| `aeterna_knowledge_query` | Query knowledge repository |
| `aeterna_knowledge_propose` | Propose new knowledge item |
| `aeterna_graph_query` | Query graph relationships and traversals |
| `aeterna_graph_neighbors` | Find directly related memories |
| `aeterna_graph_path` | Find shortest path between memories |
| `aeterna_context_assemble` | Assemble hierarchical context |
| `aeterna_note_capture` | Capture trajectory events for distillation |
| `aeterna_hindsight_query` | Query learned error patterns |
| `aeterna_meta_loop_status` | Inspect meta-loop state |
| `aeterna_sync_status` | Check sync status |
| `aeterna_governance_status` | Check governance state |

#### Scenario: Tool schema definition
- **WHEN** OpenCode requests tool definitions
- **THEN** the plugin SHALL return Zod-based schemas for each tool
- **AND** each schema SHALL include descriptions for all parameters

#### Scenario: Memory add tool invocation
- **WHEN** the AI invokes `aeterna_memory_add` with content
- **THEN** the plugin SHALL create a memory entry in Aeterna
- **AND** the plugin SHALL return confirmation with memory ID and computed importance

#### Scenario: Knowledge query tool invocation
- **WHEN** the AI invokes `aeterna_knowledge_query` with a query
- **THEN** the plugin SHALL search the knowledge repository
- **AND** the plugin SHALL return formatted results with relevance scores

#### Scenario: Plug-in calls only served routes and tools
- **WHEN** the server test suite runs
- **THEN** every HTTP route and MCP tool the plug-in client calls SHALL exist on the server
- **AND** the test SHALL fail naming each route or tool that does not

### Requirement: Tool Execute Before Hook

The system SHALL implement the `tool.execute.before` hook to enrich Aeterna tool arguments before execution. Authorisation is the server's: the hook SHALL NOT call a separate permission route.

#### Scenario: Aeterna tool argument enrichment
- **WHEN** an Aeterna tool is about to be executed
- **AND** a session context is active
- **THEN** the plugin SHALL add the session id to the arguments

#### Scenario: Permission pre-check
- **WHEN** `aeterna_knowledge_propose` is about to be executed
- **THEN** the plugin SHALL NOT pre-check proposal permission
- **AND** the server SHALL refuse a proposal the caller may not make

### Requirement: Tool Execute After Hook

The system SHALL implement the `tool.execute.after` hook to capture tool executions as working memory.

#### Scenario: Tool execution capture
- **WHEN** any tool execution completes
- **AND** a session context is active
- **THEN** the plugin SHALL record the execution in Aeterna
- **AND** the plugin SHALL include tool name, arguments, output, and timestamp

#### Scenario: Captured arguments reflect executed tool call
- **WHEN** the plugin captures a completed tool execution
- **THEN** the stored execution record SHALL preserve the executed arguments for that tool call
- **AND** the plugin SHALL NOT replace captured arguments with an empty placeholder object

#### Scenario: Significance detection
- **WHEN** a tool execution is captured
- **THEN** the plugin SHALL NOT flag it for promotion
- **AND** promotion SHALL be an explicit `aeterna_memory_promote` call

#### Scenario: Error pattern detection
- **WHEN** a tool execution is captured
- **THEN** the plugin SHALL record the tool and outcome in the session's execution history
- **AND** the plugin SHALL NOT send a promotion flag to the server

### Requirement: Permission Hook

The system SHALL implement the `permission.ask` hook so that Aeterna tools do not prompt locally: the server authorises every call by the caller's roles and governance, and refuses what the caller may not do.

#### Scenario: Knowledge proposal permission
- **WHEN** `aeterna_knowledge_propose` requires permission
- **THEN** the plugin SHALL allow it
- **AND** the server SHALL refuse the proposal when the caller lacks proposal permission

#### Scenario: Sensitive operation permission
- **WHEN** a tool accesses team or org level resources
- **THEN** the plugin SHALL allow it
- **AND** the server SHALL check scope-appropriate permissions and audit the call

### Requirement: Event Hook

The system SHALL implement the `event` hook to handle session lifecycle events.

#### Scenario: Session end event
- **WHEN** an OpenCode session ends
- **THEN** the plugin SHALL call `client.sessionEnd()`
- **AND** the plugin SHALL send the session summary, built from the captured executions, to `POST /api/v1/sessions/{id}/end`

#### Scenario: Session start event
- **WHEN** a new OpenCode session starts
- **THEN** the plugin SHALL initialize session context

#### Scenario: Session startup does not create duplicate backend sessions
- **WHEN** the plugin starts and later receives the `session.start` event for the same OpenCode session
- **THEN** the plugin SHALL maintain a single active Aeterna session context for that OpenCode session
- **AND** the plugin SHALL NOT create duplicate backend sessions for the same logical start
