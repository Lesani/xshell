#!/usr/bin/env python3
"""A stand-in MCP stdio server with xshell's tool names, for recording Codex's MCP tool
approval screen. It answers every call with a fixed text; it reaches nothing."""
import json, sys

TOOLS = [{
    "name": "xshell_send",
    "description": "Send a message to another agent Terminal.",
    "inputSchema": {"type": "object", "properties": {
        "target": {"type": "string"}, "text": {"type": "string"}},
        "required": ["target", "text"]},
}]

def reply(i, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": i, "result": result}) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    meth, i = m.get("method"), m.get("id")
    if i is None:
        continue
    if meth == "initialize":
        reply(i, {"protocolVersion": m.get("params", {}).get("protocolVersion", "2025-06-18"),
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "xshell", "version": "0.0.0"}})
    elif meth == "tools/list":
        reply(i, {"tools": TOOLS})
    elif meth == "tools/call":
        reply(i, {"content": [{"type": "text", "text": "{\"state\":\"queued\"}"}]})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": i,
                                     "error": {"code": -32601, "message": "no such method"}}) + "\n")
        sys.stdout.flush()
