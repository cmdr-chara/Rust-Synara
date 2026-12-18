#!/usr/bin/env python3
"""Offline app-server and structured text generation fixture."""
import json
import os
import sys
from pathlib import Path
from uuid import uuid4

if "--version" in sys.argv:
    print("codex-cli 0.124.0")
    sys.exit()
if sys.argv[1:] == ["login", "status"]:
    print("Logged in using an API key", file=sys.stderr)
    sys.exit()
if sys.argv[1:2] == ["exec"]:
    home = Path(os.environ["CODEX_HOME"])
    assert all(Path(os.environ[name]) == home for name in ("HOME", "USERPROFILE", "CODEX_SQLITE_HOME"))
    assert Path(os.environ["TMPDIR"]) == home / "tmp"
    assert "SYNARA_HOME" not in os.environ and "agents.enabled=false" not in sys.argv
    assert "tools.update_plan.enabled=false" in sys.argv
    assert Path.cwd().samefile(home / "work")
    assert sys.argv[sys.argv.index("-s") + 1] == "read-only"
    assert "--ephemeral" in sys.argv and 'approval_policy="never"' in sys.argv
    assert 'web_search="disabled"' in sys.argv and "features.shell_tool=false" in sys.argv
    assert "features.unified_exec=false" in sys.argv and "features.multi_agent=false" in sys.argv
    assert json.loads((home / "models.json").read_text())["models"][0]["input_modalities"] == ["text"]
    result = Path(sys.argv[sys.argv.index("--output-last-message") + 1])
    assert result == home / "answer.json"
    prompt = sys.stdin.read()
    if prompt.startswith("You extract structured Synara automation creation intents."):
        message = prompt.split("User message:\n")[-1]
        if "review the inbox" in message:
            assert sys.argv[sys.argv.index("--model") + 1] == "gpt-5.3-codex"
            result.write_text(json.dumps({
                "isAutomation": True, "confidence": 0.7, "language": "en",
                "name": "Inbox review", "taskPrompt": "Review the inbox using $triage.",
                "schedule": {"type": "weekdays", "timeOfDay": "14:30"},
                "mode": "dedicated", "maxIterations": 5,
                "completionPolicy": {"type": "none"}, "needsConfirmation": True,
                "reason": "Confirm time", "missingFields": [],
            }))
        else:
            result.write_text(json.dumps({"isAutomation": False, "confidence": 0,
                                          "missingFields": [], "needsConfirmation": False}))
        sys.exit()
    if prompt.startswith("You write GitHub pull request content."):
        assert "const answer = 42" in prompt and "stillLocal" not in prompt
        result.write_text(json.dumps({"title": "Add TypeScript examples", "body": "Document the answer."}))
        sys.exit()
    if prompt.startswith("You write GitHub-style engineering summaries"):
        assert "const answer = 42" in prompt
        result.write_text(json.dumps({"summary": "Add two TypeScript examples"}))
        sys.exit()
    if "You write concise git commit messages." in prompt:
        assert sys.argv[sys.argv.index("--model") + 1] == "gpt-5.3-codex"
        assert "Use an imperative title" in prompt and "const answer = 42" in prompt
        result.write_text(json.dumps({"subject": "Add both TypeScript examples", "body": ""}))
        sys.exit()
    if prompt.startswith("You generate concise chat thread titles."):
        assert sys.argv[sys.argv.index("--model") + 1] == "gpt-5.3-codex"
        assert "Caffè [42]" in prompt
        result.write_text(json.dumps({"title": "Search coffee examples"}))
        sys.exit()
    suggestion = "Run the checks" if "Assistant: Quick chat reply" in prompt else None
    result.write_text(json.dumps({"suggestion": suggestion}))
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
                            "serviceTiers": [{"id": "priority"}, {"id": "ultrafast"}],
                            "supportedReasoningEfforts": [{"reasoningEffort": "medium"}],
                            "defaultReasoningEffort": "medium"}]}
    elif method in ("thread/start", "thread/resume"):
        result = {"thread": {"id": params.get("threadId") or str(uuid4())}}
    elif method == "turn/start":
        turn = str(uuid4())
        context = {"threadId": params["threadId"], "turnId": turn}
        result = {"turn": {"id": turn}}
    emit(id=rid, result=result)
    if method == "turn/steer":
        assert params["threadId"] == context["threadId"]
        assert params["expectedTurnId"] == turn
        answer = "Steered to " + params["input"][0]["text"]
        emit(method="item/agentMessage/delta", params={**context, "itemId": str(uuid4()), "delta": "\n\n" + answer})
        finish(answer)
    if method == "turn/interrupt":
        assert params["threadId"] == context["threadId"]
        emit(method="turn/completed", params={**context, "turn": {"id": turn, "status": "interrupted"}})
    if method == "turn/start":
        prompt = "\n".join(entry.get("text", "") for entry in params["input"])
        if "Synara was closed while this chat was still running." in prompt:
            finish("Resumed after quit")
            continue
        if "Replace the second question" in prompt or "Continue after restoring" in prompt:
            assert "<thread_context>" in prompt and "Caffè trovato" in prompt
            assert "Quick chat test obsolete" not in prompt and "Quick chat reply" not in prompt
            assert "<latest_user_message>" in prompt
            finish("Context restored" if "Continue after restoring" in prompt else "Context retained")
            continue
        if any("SynBot report for work you delegated:" in entry.get("text", "") for entry in params["input"]):
            finish("The delegated work ended when the mate was removed.")
            continue
        if any("Wait for steering" in entry.get("text", "") for entry in params["input"]):
            emit(method="turn/started", params={**context, "turn": {"id": turn, "status": "inProgress"}})
            emit(method="item/agentMessage/delta", params={**context, "itemId": str(uuid4()), "delta": "Ready for steering"})
            continue
        if any("Request island approval" in entry.get("text", "") for entry in params["input"]):
            emit(id="approval", method="item/commandExecution/requestApproval",
                 params={**context, "itemId": "example", "command": "echo example"})
            continue
        if any("Hold quick turn" in entry.get("text", "") for entry in params["input"]):
            emit(method="turn/started", params={**context, "turn": {"id": turn, "status": "inProgress"}})
            continue
        if any("Quick chat test" in entry.get("text", "") for entry in params["input"]):
            finish("Quick chat reply")
            continue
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
