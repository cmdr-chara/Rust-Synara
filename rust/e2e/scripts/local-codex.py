#!/usr/bin/env python3
"""Offline app-server fixture. No commands or filesystem operations are performed."""
import json
import sys
from uuid import uuid4

if "--version" in sys.argv:
    print("codex-cli 0.124.0")
    sys.exit()
if sys.argv[1:] == ["login", "status"]:
    print("Logged in using an API key", file=sys.stderr)
    sys.exit()
if "app-server" not in sys.argv:
    sys.exit(1)


def emit(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)


def finish(text):
    item = {"id": str(uuid4()), "type": "agentMessage", "text": text}
    emit(method="item/completed", params={**context, "item": item})
    emit(method="turn/completed", params={**context, "turn": {"id": turn, "status": "completed"}})


for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    rid = message["id"]
    method = message.get("method")
    params = message.get("params") or {}
    if rid == "question":
        answers = message["result"]["answers"]
        assert answers["palette"]["answers"] == ["Blue"]
        assert answers["note"]["answers"] == ["Compact"]
        emit(id="approval", method="item/commandExecution/requestApproval",
             params={**context, "itemId": "example", "command": "echo example"})
        continue
    if rid == "approval":
        assert message["result"]["decision"] == "accept"
        finish("Answers confirmed")
        continue
    result = {}
    if method == "initialize":
        result = {"userAgent": "offline-fixture"}
    elif method == "model/list":
        result = {"data": [{"id": "gpt-5.3-codex", "displayName": "Local Codex",
                            "supportedReasoningEfforts": [{"reasoningEffort": "medium"}],
                            "defaultReasoningEffort": "medium"}]}
    elif method in ("thread/start", "thread/resume"):
        result = {"thread": {"id": params.get("threadId") or str(uuid4())}}
    elif method == "turn/start":
        turn = str(uuid4())
        context = {"threadId": params["threadId"], "turnId": turn}
        result = {"turn": {"id": turn}}
    emit(id=rid, result=result)
    if method == "turn/start":
        if params["collaborationMode"]["mode"] == "plan":
            item = {"id": str(uuid4()), "type": "plan", "text": "# Build palette\nUse blue."}
            emit(method="item/completed", params={**context, "item": item})
            finish("Plan ready")
            continue
        if any("PLEASE IMPLEMENT THIS PLAN:" in entry.get("text", "") for entry in params["input"]):
            finish("Palette implemented")
            continue
        emit(id="question", method="item/tool/requestUserInput", params={**context, "questions": [
            {"id": "palette", "header": "Palette", "question": "Which color?",
             "options": [{"label": "Red"}, {"label": "Blue"}]},
            {"id": "note", "header": "Layout", "question": "Any notes?", "options": []}
        ]})
