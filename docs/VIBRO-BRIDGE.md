# Vibro bridge (shroom-bridge)

Goal: participate in PC shroom chats from Vibro on the phone, over the tailnet.

Shape:
- crates/bridge is a small standalone binary (shroom-bridge) in this repo.
- It opens the same durable Local node the UI uses (data dir + /mycelium),
  so sessions, transcripts and app state are the PC chats themselves,
  not a copy. If the node cannot be opened (UI holding it), it exits with
  a clear message; run it instead of the UI, or: mesh convergence means a
  later UI open sees everything the bridge wrote.
- It also opens the shared Link (Where::Tailnet(data/mycelium/mesh)) like
  the UI, publishing Body/Log snapshots per session and folding Heard
  snapshots back into the local store, so bridge and UI participants
  converge on one stream (see docs/MESH.md, The seam).
- HTTP/1.1 only, hand-rolled on tokio TcpListener (no new deps). Bearer
  token auth on every route except /v1/health. Bind 0.0.0.0:8787 by
  default (SHROOM_BRIDGE_ADDR); the phone reaches it by tailnet name/IP.
  A token is required: SHROOM_BRIDGE_TOKEN, else one is generated and
  printed once at startup.

Projects: SHROOM_BRIDGE_PROJECTS (colon-separated absolute paths),
defaulting to the current directory. A session id is project + doc,
percent-encoded in URLs; directory carries the project path.

Wire protocol (JSON):
- GET  /v1/health            {ok, version}
- GET  /v1/sessions          [{id, directory, title, modelId, updatedAt, running}]
- POST /v1/sessions          {directory, title} -> session info (creates doc)
- GET  /v1/sessions/{id}/messages?recent=1
                               [{id, role, text, reasoning, tools[], error}]
- POST /v1/sessions/{id}/turns {messageId, text, modelId?, effort?} -> 202
                               appends the user record (idempotent on
                               messageId) and runs the agent headlessly,
                               appending assistant/tool records as they land
- POST /v1/sessions/{id}/abort
- GET  /v1/sessions/{id}/running   {running}
- GET  /v1/sessions/{id}/permissions  [] (v1: no remote approvals; runs use
                               shroom own tool policy exactly as a local run)
- GET  /v1/models            [{id: provider/model, name, providerId}]
- GET  /v1/events            SSE stream of IntegrationEvent-shaped JSON:
                               sessions_changed, message_updated{message},
                               text_delta{messageId,text,reasoning,append},
                               running_changed{sessionId,running}

Agent runs: built like the UI turn (Agent::new(model).effort.context
(key, window, summarizers, compactor).host(js host, docs).cwd(project)
.inbox(steer).cache_key) with provider keys loaded from app state
(load_keys into env, same as UI boot). Updates stream to the session
Live slot + SSE deltas; on finish the final records join the Log slot
and a Log/Body snapshot is published on the Link.

Vibro side: lib/data/integrations/shroom/ implements AgentIntegration
against this protocol (mapping in its own file), registered in
builtinIntegrations; a sessions/chat page and a connect dialog
(host/port/token persisted in SharedPreferences) are the UI surface.