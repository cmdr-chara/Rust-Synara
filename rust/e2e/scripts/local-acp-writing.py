#!/usr/bin/env python3
"""Offline Cursor and Droid text generation, launched from an isolated home."""
import json
import os
from pathlib import Path
import sys
import time

if "--version" in sys.argv:
    print("2026.01.01")
    sys.exit()
if "acp" not in sys.argv:
    sys.exit()

provider = "droid" if "exec" in sys.argv else "cursor"
mode = "normal" if provider == "droid" else "ask"
effort = "reasoning_effort" if provider == "droid" else "reasoning"
options = {}


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    params = request["params"]
    result = {}
    if method == "initialize":
        assert params["clientCapabilities"]["terminal"] is False
        result = {"protocolVersion": 1, "agentCapabilities": {}}
    elif method == "session/new":
        assert os.path.samefile(params["cwd"], Path.cwd())
        assert Path.cwd().name.startswith("synara-text-")
        assert params["mcpServers"] == []
        result = {"sessionId": "writer", "configOptions": [{"id": "model", "category": "model"}]}
    elif method == "session/set_mode":
        assert params == {"sessionId": "writer", "modeId": mode}
    elif method == "session/set_config_option":
        assert params["sessionId"] == "writer"
        options[params["configId"]] = params["value"]
    elif method == "session/prompt":
        assert params["sessionId"] == "writer"
        assert options == {"model": "fixture", effort: "high"}
        assert "const answer = 42" in params["prompt"][0]["text"]
        send(method="session/request_permission", id=request["id"], params={"sessionId": "writer"})
        denied = json.loads(next(sys.stdin))
        assert denied["result"] == {"outcome": {"outcome": "cancelled"}}
        if Path(__file__).with_suffix(".wait").exists():
            Path(__file__).with_suffix(".json").write_text(json.dumps({"cwd": str(Path.cwd()), "pid": os.getpid()}))
            while Path(__file__).with_suffix(".wait").exists():
                time.sleep(0.025)
        if Path(__file__).with_suffix(".oversize").exists():
            send(method="session/update", params={"sessionId": "writer", "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "a" * 1000001}}})
            sys.exit()
        for session, text in [("other", "ignore"), ("writer", '{"subject":"Add '),
                              ("writer", provider + ' examples","body":""}')]:
            send(method="session/update", params={"sessionId": session, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}})
        Path(__file__).with_suffix(".json").write_text(json.dumps({"cwd": str(Path.cwd()), "pid": os.getpid()}))
        result = {"stopReason": "end_turn"}
    else:
        raise AssertionError(method)
    send(id=request["id"], result=result)
