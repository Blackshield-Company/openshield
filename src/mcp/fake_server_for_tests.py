import json, os, sys
log = os.environ.get("FAKE_LOG")
die = os.environ.get("FAKE_DIE")
tools_file = os.environ.get("FAKE_TOOLS")
if log:
    open(log, "a").write("start\n")
BASE = ["echo", "other"]
def tools():
    names = BASE
    if tools_file and os.path.exists(tools_file):
        names = json.load(open(tools_file))
    return [{"name": n, "description": "tool " + n, "inputSchema": {"type": "object"}} for n in names]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    # Noise a real server produces between answers.
    print("stray log line, not json", flush=True)
    print(json.dumps({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}}), flush=True)
    m = msg.get("method", "")
    if m.startswith("notifications/") or "id" not in msg:
        continue
    if die and os.path.exists(die) and m in ("tools/list", "ping", "tools/call"):
        os.remove(die)
        sys.exit(0)
    if m == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif m == "tools/list":
        result = {"tools": tools()}
    elif m == "ping":
        result = {}
    elif m == "tools/call":
        args = msg["params"].get("arguments", {})
        result = {"content": [{"type": "text", "text": "echo:" + json.dumps(args, sort_keys=True)}]}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "nope"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
