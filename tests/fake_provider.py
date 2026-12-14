#!/usr/bin/python3
"""Protocol doubles for the official provider CLIs used by the PTY tests."""

import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import time

PROVIDER = {"codex": "gpt", "claude": "claude", "agy": "gemini", "grok": "grok", "ssh": "ssh"}[
    Path(sys.argv[0]).name
]
CASE = os.environ.get("MOMOSE_TEST_CASE", "pwd")
STATE = Path(os.environ["MOMOSE_TEST_STATE"])
ACCOUNT = STATE / f"{PROVIDER}.signed-in"


def emit(value, stream=sys.stdout):
    print(json.dumps(value, ensure_ascii=False), file=stream, flush=True)


def receive(stream=sys.stdin):
    return json.loads(stream.readline())


def log(*entry):
    with (STATE / "calls.jsonl").open("a") as stream:
        emit([PROVIDER, *entry], stream)


def auth(args):
    if args in (["login", "status"], ["login", "--status"], ["auth", "status", "--json"]):
        if PROVIDER == "claude":
            emit({"loggedIn": ACCOUNT.exists()})
        sys.exit(0 if ACCOUNT.exists() else 1)
    if PROVIDER == "gemini" and args == ["help", "login"]:
        print("Sign in to your account\n --status")
        return
    if PROVIDER == "gemini" and args == []:
        assert os.isatty(sys.stdin.fileno())
        print("? for shortcuts", flush=True)
        assert sys.stdin.readline().rstrip() == "/logout"
        log("logout", "/logout")
        if CASE != "auth-no-confirm":
            ACCOUNT.unlink()
        return
    if PROVIDER == "claude":
        assert args[0] == "auth"
        args = args[1:]
    assert args in (["login"], ["logout"]), args
    log(args[0])
    if CASE == "auth-failure":
        sys.exit(71)
    if CASE != "auth-no-confirm":
        if args == ["login"]:
            ACCOUNT.touch()
        else:
            ACCOUNT.unlink(missing_ok=True)


class Mcp:
    def __init__(self, config):
        self.process = subprocess.Popen(
            [config["command"], *config["args"]],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        self.request(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})
        assert receive(self.process.stdout)["result"]["protocolVersion"] == "2025-06-18"
        self.request(2, "tools/list", {})
        assert {t["name"] for t in receive(self.process.stdout)["result"]["tools"]} == {
            "run_shell", "ask_user"
        }

    def request(self, id_, method, params):
        emit({"jsonrpc": "2.0", "id": id_, "method": method, "params": params}, self.process.stdin)

    def call(self, id_, name, **arguments):
        self.request(id_, "tools/call", {"name": name, "arguments": arguments})

    def result(self, id_):
        message = receive(self.process.stdout)
        assert message["id"] == id_, message
        assert not message["result"]["isError"], message
        return json.loads(message["result"]["content"][0]["text"])

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=5)


class CodexTools:
    def call(self, id_, name, **arguments):
        emit({
            "id": id_, "method": "item/tool/call",
            "params": {"threadId": "thread", "turnId": "turn", "callId": str(id_),
                       "tool": name, "arguments": arguments},
        })

    def result(self, id_):
        message = receive()
        assert message["id"] == id_, message
        assert message["result"]["success"], message
        return json.loads(message["result"]["contentItems"][0]["text"])


def work(tools):
    if CASE in ("immediate", "text-only"):
        return
    if CASE == "overlap":
        tools.call(
            30, "run_shell",
            command="printf 'INSTALLER_READY\\n'; touch shell-ready; read -r key; "
                    "printf 'SHELL_ANSWER=%s\\n' \"$key\"",
        )
        deadline = time.monotonic() + 8
        while not Path("shell-ready").exists():
            assert time.monotonic() < deadline
            time.sleep(.015)
        tools.call(31, "ask_user", question="Agent choice?", options=["alpha", "beta"])
        log("agent-answer", tools.result(31)["answer"])
        shell = tools.result(30)
        assert shell["exit_status"] == 0 and "SHELL_ANSWER=y\n" in shell["output"], shell
        log("shell-output", shell["output"])
        return
    if CASE in ("question", "waiting-cancel", "manual-before"):
        tools.call(20, "ask_user", question="작업 경로?", options=["/var/tmp", "/tmp"])
        log("ask-started")
        answer = tools.result(20)["answer"]
        log("agent-answer", answer)
        command = f"printf '%s\\n' {shlex.quote(answer)}"
    elif CASE == "native-question":
        emit({
            "id": 21, "method": "item/tool/requestUserInput",
            "params": {
                "threadId": "thread", "turnId": "turn", "itemId": "item", "isBlocking": True,
                "questions": [{
                    "id": "location", "header": "Directory", "question": "작업 경로?",
                    "options": [{"label": "/var/tmp", "description": "persistent tmp"},
                                {"label": "/tmp", "description": "temporary"}],
                }],
            },
        })
        message = receive()
        assert message["id"] == 21, message
        answer = message["result"]["answers"]["location"]["answers"][0]
        log("agent-answer", answer)
        command = f"printf '%s\\n' {shlex.quote(answer)}"
    elif CASE == "sudo-isolation":
        assert "password unset" in subprocess.check_output(["ai", "sudo", "status"], text=True)
        command = "ai sudo status"
    elif CASE == "persistent":
        tools.call(19, "run_shell", command="cd subdir\nexport MOMOSE_TEST_WORD='hello world'")
        assert tools.result(19)["exit_status"] == 0
        command = "printf '%s=%s\\n' \"$PWD\" \"$MOMOSE_TEST_WORD\"; false"
    elif CASE == "search-timeout":
        tools.call(20, "run_shell", timeout_seconds=1,
                   command='cd subdir && printf "SEARCH_PARTIAL\\n"; '
                           'bash -c \'trap "" INT; exec sleep 30\' | cat')
        partial = tools.result(20)
        assert partial["exit_status"] == 124 and partial["timed_out"], partial
        assert "SEARCH_PARTIAL\n" in partial["output"], partial
        tools.call(21, "run_shell", command="read -r unused", timeout_seconds=1)
        builtin = tools.result(21)
        assert builtin["exit_status"] == 124 and builtin["timed_out"], builtin
        command = "pwd"
    elif CASE == "automatic-search-timeout":
        Path("voucher-audit").mkdir()
        os.mkfifo("waiting-content")
        tools.call(20, "run_shell", command="find . -maxdepth 4 -iname '*voucher*'; echo ---; "
                   "grep -rli --devices=read voucher --include='*' -l . 2>/dev/null | head -20")
        partial = tools.result(20)
        assert partial["exit_status"] == 124 and partial["timed_out"], partial
        assert "./voucher-audit\n" in partial["output"], partial
        tools.call(21, "run_shell", command="cd -- voucher-audit")
        assert tools.result(21)["exit_status"] == 0
        command = "pwd"
    elif CASE == "job-cancel":
        tools.call(
            20, "run_shell",
            command='printf "\\033[?1049h\\033[?1000;1002h\\033[?1003"; sleep .12; '
                    'printf ";1004;1006h\\033[?1005h\\033[?1005l"; '
                    'sleep 300 & child=$!; echo "$child" > long-job; wait',
        )
        tools.result(20)
        return
    else:
        command = "pwd"
    tools.call(22, "run_shell", command=command)
    result = tools.result(22)
    assert result["exit_status"] == (1 if CASE == "persistent" else 0), result
    log("shell-output", result["output"])


def codex():
    def reply(request, result):
        emit({"id": request["id"], "result": result})

    def event(method, **params):
        emit({"method": method, "params": {"threadId": "thread", **params}})

    request = receive()
    assert request["method"] == "initialize" and request["params"]["capabilities"]["experimentalApi"]
    reply(request, {})
    assert receive()["method"] == "initialized"
    request = receive()
    assert request["method"] == "thread/start"
    assert request["params"]["cwd"] == str(Path.cwd())
    assert {item["name"] for item in request["params"]["dynamicTools"]} == {"run_shell", "ask_user"}
    reply(request, {"thread": {"id": "thread"}})
    request = receive()
    goal = request["method"] == "thread/goal/set"
    if goal:
        log("goal", request["params"]["objective"])
        if CASE == "unsupported":
            emit({"id": request["id"], "error": {"code": -32601, "message": "Method not found"}})
            return
        reply(request, {"goal": {"status": "active"}})
        event("thread/goal/updated", goal={"status": "active"})
    else:
        assert request["method"] == "turn/start", request
        log("prompt", request["params"]["input"][0]["text"])
        reply(request, {"turn": {"id": "turn", "status": "inProgress"}})
    event("turn/started", turn={"id": "turn", "status": "inProgress"})
    tools = CodexTools()
    if CASE == "navigate":
        assert "MOMOSE_AI_CWD_REPLY" not in os.environ
        assert "MOMOSE_AI_BASH_PROMPT" not in os.environ
        tools.call(20, "run_shell", command="cd -- no-such-dir", return_to_shell=True)
        assert tools.result(20)["exit_status"] != 0
        tools.call(21, "run_shell", command="cd -- " + shlex.quote("target ' directory"),
                   return_to_shell=True)
        assert tools.result(21)["exit_status"] == 0
        log("navigation", receive()["method"])
        event("item/agentMessage/delta", delta="이동했습니다")
        return
    if CASE == "cancel-after-cd":
        tools.call(20, "run_shell", command="cd subdir && printf 'WAITING_IN_SUBDIR\\n' && read -r answer")
        assert receive()["method"] == "turn/interrupt"
        return
    if CASE in ("ssh-handoff", "ssh-handoff-failed"):
        tools.call(22, "run_shell", command="ssh ssh-test.invalid", handoff_terminal=True)
        tools.result(22)
        event("item/agentMessage/delta", delta="SSH 세션이 종료되어 로컬 터미널로 돌아왔습니다.")
    elif CASE == "interactive-codex":
        event("item/agentMessage/delta", delta="작업공간에서 OCR 관련 폴더를 찾고, ")
        event("item/agentMessage/delta", delta="해당 폴더에서 Codex를 실행하겠습니다.")
        tools.call(22, "run_shell", command="find . -type d -name ocr")
        found = tools.result(22)
        assert found["exit_status"] == 0 and found["output"] == "./ocr\n", found
        event("item/agentMessage/delta", delta="찾은 폴더로 이동하겠습니다.")
        tools.call(23, "run_shell", command="cd ocr && codex")
        nested = tools.result(23)
        assert nested["exit_status"] == 0
    elif CASE == "generic-cd":
        tools.call(20, "run_shell", command="cd subdir")
        assert tools.result(20)["exit_status"] == 0
    else:
        work(tools)
    if CASE in ("text-only", "generic-cd"):
        event("item/agentMessage/delta", delta="TEXT_REPLY")
    if goal:
        event("turn/completed", turn={"id": "turn", "status": "completed"})
        event("turn/started", turn={"id": "turn2", "status": "inProgress"})
        event("thread/goal/updated", goal={"status": "complete"})
    event("turn/completed", turn={"id": "turn2" if goal else "turn", "status": "completed"})
    sys.stdin.read()
    if CASE == "late-failure":
        sys.exit(74)


def acp(args):
    assert args == (["acp"] if PROVIDER == "gemini" else ["agent", "--no-leader", "stdio"])

    def reply(request, result):
        emit({"jsonrpc": "2.0", "id": request["id"], "result": result})

    def update(update, method="session/update"):
        emit({"jsonrpc": "2.0", "method": method, "params": {"sessionId": "session", "update": update}})

    request = receive()
    assert request["method"] == "initialize" and request["jsonrpc"] == "2.0", request
    assert request["params"]["clientCapabilities"]["elicitation"]["form"] == {}
    reply(request, {"protocolVersion": 1})
    request = receive()
    assert request["method"] == "session/new", request
    assert request["params"]["cwd"] == str(Path.cwd())
    tools = Mcp(request["params"]["mcpServers"][0])
    try:
        reply(request, {"sessionId": "session"})
        update({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [] if CASE == "unsupported" else [{"name": "goal"}],
        })
        prompt = receive()
        assert prompt["method"] == "session/prompt" and prompt["params"]["sessionId"] == "session"
        initial = prompt["params"]["prompt"][0]["text"]
        goal = initial.startswith("/goal ")
        log("goal" if goal else "prompt", initial[6:] if goal else initial)
        if goal and PROVIDER == "grok":
            update({"sessionUpdate": "goal_updated", "status": "active"}, "_x.ai/session/update")
            reply(prompt, {"stopReason": "end_turn"})
        if PROVIDER == "gemini":
            emit({
                "jsonrpc": "2.0", "id": 11, "method": "session/request_permission",
                "params": {
                    "sessionId": "session",
                    "toolCall": {"name": "call_mcp_tool", "kind": "execute",
                                 "title": "MCP Tool run_shell",
                                 "rawInput": {"ServerName": "momose", "ToolName": "run_shell"}},
                    "options": [{"kind": "allow_once", "optionId": "go", "name": "Allow"},
                                {"kind": "reject_once", "optionId": "stop", "name": "Deny"}],
                },
            })
            permission = receive()
            assert permission["id"] == 11
            assert permission["result"]["outcome"] == {"outcome": "selected", "optionId": "go"}
        if CASE == "acp-form":
            emit({
                "jsonrpc": "2.0", "id": 12, "method": "elicitation/create",
                "params": {
                    "sessionId": "session", "toolCallId": "ask", "mode": "form",
                    "message": "The agent has a question.",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "q1": {"type": "string", "title": "작업 경로?",
                                   "oneOf": [{"const": "1", "title": "/tmp"},
                                             {"const": "2", "title": "/var/tmp"}]},
                            "q1_other": {"type": "string", "title": "Other"},
                        },
                    },
                },
            })
            answer = receive()
            assert answer["id"] == 12 and answer["result"]["action"] == "accept"
            log("form-content", answer["result"]["content"])
            tools.call(22, "run_shell", command="pwd")
            assert tools.result(22)["exit_status"] == 0
        else:
            work(tools)
        if goal and PROVIDER == "grok":
            update({"sessionUpdate": "goal_updated", "status": "complete"}, "_x.ai/session/update")
        else:
            if PROVIDER == "gemini":
                update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}})
            reply(prompt, {"stopReason": "end_turn"})
        sys.stdin.read()
    finally:
        tools.close()


def claude(args):
    assert args[:5] == ["--print", "--input-format", "stream-json", "--output-format", "stream-json"]
    assert args[args.index("--disallowedTools") + 1] == "Bash"
    config = json.loads(args[args.index("--mcp-config") + 1])["mcpServers"]["momose"]
    tools = Mcp(config)
    try:
        prompt = receive()
        assert prompt["type"] == "user"
        initial = prompt["message"]["content"][0]["text"]
        goal = initial.startswith("/goal ")
        log("goal" if goal else "prompt", initial[6:] if goal else initial)
        emit({
            "type": "system", "subtype": "init", "session_id": "session",
            "slash_commands": [] if CASE == "unsupported" else ["goal"],
            "mcp_servers": [{"name": "momose", "status": "connected"}],
        })
        if goal:
            emit({"type": "assistant", "message": {"content": [{"type": "text", "text": "Goal set: " + initial[6:]}]}})
        work(tools)
        emit({"type": "result", "subtype": "success", "session_id": "session", "is_error": False})
        sys.stdin.read()
    finally:
        tools.close()


args = sys.argv[1:]
if args[:1] in (["app-server"], ["--print"], ["acp"], ["agent"]):
    if CASE == "child-failure":
        print("simulated provider failure", file=sys.stderr, flush=True)
        sys.exit(73)
    if PROVIDER == "gpt":
        codex()
    elif PROVIDER == "claude":
        claude(args)
    else:
        acp(args)
elif PROVIDER == "ssh":
    assert args == ["ssh-test.invalid"]
    assert all(stream.isatty() for stream in (sys.stdin, sys.stdout, sys.stderr))
    assert os.tcgetpgrp(sys.stdin.fileno()) == os.getpgrp()
    log("remote-input", input("ssh-test.invalid> "))
    print("Connection to ssh-test.invalid closed.", flush=True)
    sys.exit(37 if CASE == "ssh-handoff-failed" else 0)
elif PROVIDER == "gpt" and not args and CASE == "interactive-codex":
    assert all(stream.isatty() for stream in (sys.stdin, sys.stdout, sys.stderr))
    assert os.tcgetpgrp(sys.stdin.fileno()) == os.getpgrp()
    log("interactive-codex-cwd", str(Path.cwd()))
    log("interactive-codex-input", input("nested-codex> "))
else:
    auth(args)
