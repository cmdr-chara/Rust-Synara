#!/usr/bin/env python3
"""Offline Cursor CLI for provider discovery and ACP session import."""
import json
import os
import sys

if "--version" in sys.argv:
    print("2026.01.01")
elif "status" in sys.argv:
    print("Logged in")
elif "models" in sys.argv:
    print("fixture - Fixture")
else:
    for line in sys.stdin:
        request = json.loads(line)
        reply = {"jsonrpc": "2.0", "id": request["id"]}
        if request["method"] == "initialize":
            reply["result"] = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
        elif request["method"] == "session/load":
            params = request["params"]
            if params["sessionId"] == "cursor-42" and os.path.samefile(params["cwd"], os.getcwd()):
                reply["result"] = {}
            else:
                reply["error"] = {"code": -32602, "message": "Unknown Cursor session"}
        else:
            reply["error"] = {"code": -32601, "message": "Unsupported method"}
        print(json.dumps(reply), flush=True)
