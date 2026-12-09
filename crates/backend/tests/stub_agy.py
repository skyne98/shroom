#!/usr/bin/env python3
"""Stub agy for tests: speaks the ACP frames shroom uses and calls the MCP
server it is given, so the whole chain runs with no model and no tokens."""
import json, sys, threading, urllib.request, os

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
write_lock = threading.Lock()
def out(o):
    with write_lock:
        sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()

def mcp_call(name, args):
    mcp["id"] += 1
    body = json.dumps({"jsonrpc": "2.0", "id": mcp["id"], "method": "tools/call", "params": {"name": name, "arguments": args}}).encode()
    req = urllib.request.Request(mcp["url"], data=body, headers={"Content-Type": "application/json", "Authorization": mcp["auth"]}, method="POST")
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.loads(r.read())

session = "stub-session"
model = ["gemini-4-neon-high"]
cancelled = threading.Event()

def update(text):
    out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})

def prompt(rid, params):
    """One session/prompt, on its own thread so session/cancel is read meanwhile."""
    blocks = params.get("prompt", [])
    full = "".join(p.get("text", "") for p in blocks if p.get("type") == "text")
    # shroom puts its instructions and earlier turns first; the turn is the rest.
    text = full
    for tag in ("</shroom_instructions>", "</conversation_so_far>"):
        text = text.split(tag)[-1]
    text = text.strip()
    log("prompt " + text[:80])
    if "<shroom_instructions>" in full:
        log("instructions")
    if "<conversation_so_far>" in full:
        history = full.split("<conversation_so_far>")[1].split("</conversation_so_far>")[0]
        log("history " + " / ".join(l for l in history.strip().splitlines())[:200])
    for p in blocks:
        if p.get("type") == "image":
            log("image " + p.get("mimeType", "") + " " + str(len(p.get("data", ""))))
    # SHROOM_STUB_DIE_ONCE: the first prompt kills agy mid-turn (a crash).
    die_marker = os.environ.get("SHROOM_STUB_DIE_ONCE", "")
    if die_marker and not os.path.exists(die_marker):
        open(die_marker, "w").close()
        os._exit(3)
    reply = "stub model " + model[0]
    usage = {"inputTokens": 10, "outputTokens": 5}
    if "use two js then long" in text:
        res1 = mcp_call("js", {"title": "first", "code": "return 6*7"})
        got1 = res1.get("result", {}).get("content", [{}])[0].get("text", "")
        log("first js result " + got1[:80])
        res2 = mcp_call("js", {"title": "second", "code": "let n = 0; for (let i = 0; i < 2000000000; i++) { n += i } return 'done ' + n"})
        got2 = res2.get("result", {}).get("content", [{}])[0].get("text", "")
        log("second js result " + got2[:80])
        reply = "stale two " + got2 if cancelled.is_set() else "stub two " + got1
    elif "use long js" in text:
        res = mcp_call("js", {"title": "stub", "code": "let n = 0; for (let i = 0; i < 2000000000; i++) { n += i } return 'done ' + n"})
        got = res.get("result", {}).get("content", [{}])[0].get("text", "")
        log("long js result " + got[:80])
        reply = "stale long " + got if cancelled.is_set() else "stub long " + got
    elif "use slow js" in text:
        out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": {"sessionUpdate": "tool_call", "toolCallId": "t-slow", "name": "mcp_shroom_js"}}})
        res = mcp_call("js", {"title": "slow", "code": "const r = await sh('sleep 2'); return 'slept ' + r.code"})
        got = res.get("result", {}).get("content", [{}])[0].get("text", "")
        log("slow js result " + got[:80])
        reply = "stub slow " + got
        usage = {"inputTokens": 10, "outputTokens": 5, "thoughtTokens": 3, "cachedReadTokens": 100}
    elif "use failing js" in text:
        res = mcp_call("js", {"title": "stub", "code": "throw new Error('nope')"})
        log("failing js isError " + str(res.get("result", {}).get("isError")))
        reply = "stub failed"
    elif "use image js" in text:
        res = mcp_call("js", {"title": "stub", "code": "await read(" + json.dumps(os.environ.get("SHROOM_STUB_IMAGE", "")) + "); return 'read'"})
        kinds = [c.get("type") for c in res.get("result", {}).get("content", [])]
        log("image js content " + ",".join(kinds))
        reply = "stub image"
    elif "use js" in text:
        res = mcp_call("js", {"title": "stub", "code": "return 6*7"})
        got = res.get("result", {}).get("content", [{}])[0].get("text", "")
        log("js result " + got[:80])
        reply = "stub answer " + got + " model " + model[0]
    # A stopped turn still says something before it ends: shroom must read it
    # off, not show it in the next turn.
    update(reply)
    stop = "cancelled" if cancelled.is_set() else "end_turn"
    cancelled.clear()
    out({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": stop, "usage": usage}})

for line in sys.stdin:
    msg = json.loads(line)
    method, rid, params = msg.get("method"), msg.get("id"), msg.get("params", {})
    if method == "session/cancel":
        log("cancel")
        cancelled.set()
        continue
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
    elif method == "session/resume":
        servers = params.get("mcpServers", [])
        if servers:
            s = servers[0]
            mcp["url"] = s["url"]
            mcp["auth"] = next(h["value"] for h in s.get("headers", []) if h["name"] == "Authorization")
        sid = params.get("sessionId", session)
        log("session/resume %s servers=%d" % (sid, len(servers)))
        out({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}})
    elif method == "session/prompt":
        threading.Thread(target=prompt, args=(rid, params), daemon=True).start()
    else:
        out({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "stub: " + str(method)}})
