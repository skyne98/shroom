#!/usr/bin/env python3
"""Stub agy for tests: speaks the ACP frames shroom uses and calls the MCP
server it is given, so the whole chain runs with no model and no tokens."""
import json, sys, urllib.request, os

LOG = os.environ.get("SHROOM_STUB_LOG", "")
def log(msg):
    if LOG:
        with open(LOG, "a") as f: f.write(msg + "\n")

if len(sys.argv) > 1 and sys.argv[1] == "models":
    print("gemini-4-neon-high\tGemini 4 Neon (High)")
    print("gemini-3.8-flash-low\tGemini 3.8 Flash (Low)")
    print("claude-sonnet-5\tClaude Sonnet 5")
    sys.exit(0)

mcp = {"url": None, "auth": None, "id": 100}
def out(o): sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()

def mcp_call(name, args):
    mcp["id"] += 1
    body = json.dumps({"jsonrpc": "2.0", "id": mcp["id"], "method": "tools/call", "params": {"name": name, "arguments": args}}).encode()
    req = urllib.request.Request(mcp["url"], data=body, headers={"Content-Type": "application/json", "Authorization": mcp["auth"]}, method="POST")
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.loads(r.read())

session = "stub-session"
model = ["gemini-4-neon-high"]
for line in sys.stdin:
    msg = json.loads(line)
    method, rid, params = msg.get("method"), msg.get("id"), msg.get("params", {})
    if rid is None:
        continue
    if method == "initialize":
        out({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/set_model":
        log("set_model " + str(params.get("modelId")))
        if params.get("modelId") not in ("gemini-4-neon-high", "gemini-3.8-flash-low"):
            out({"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": "unknown model"}})
        else:
            model[0] = params.get("modelId")
            out({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/new":
        servers = params.get("mcpServers", [])
        if servers:
            s = servers[0]
            mcp["url"] = s["url"]
            mcp["auth"] = next(h["value"] for h in s.get("headers", []) if h["name"] == "Authorization")
        log("session/new servers=%d" % len(servers))
        out({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": session}})
    elif method == "session/prompt":
        text = "".join(p.get("text", "") for p in params.get("prompt", []) if p.get("type") == "text")
        log("prompt " + text[:80])
        # SHROOM_STUB_DIE_ONCE: the first prompt kills agy mid-turn (a crash).
        die_marker = os.environ.get("SHROOM_STUB_DIE_ONCE", "")
        if die_marker and not os.path.exists(die_marker):
            open(die_marker, "w").close()
            sys.exit(3)
        reply = "stub model " + model[0]
        if "use long js" in text:
            res = mcp_call("js", {"title": "stub", "code": "let n = 0; for (let i = 0; i < 2000000000; i++) { n += i } return 'done ' + n"})
            got = res.get("result", {}).get("content", [{}])[0].get("text", "")
            log("long js result " + got[:80])
            reply = "stub long " + got
        elif "use js" in text:
            res = mcp_call("js", {"title": "stub", "code": "return 6*7"})
            got = res.get("result", {}).get("content", [{}])[0].get("text", "")
            log("js result " + got[:80])
            reply = "stub answer " + got + " model " + model[0]
        out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}}})
        out({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 5}}})
    else:
        out({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "stub: " + str(method)}})
