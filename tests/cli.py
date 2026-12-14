import ctypes
import errno
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import pwd
import select
import shlex
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unittest


AI = sys.argv.pop(1)
FAKE = Path(__file__).with_name("fake_provider.py").resolve()
PROVIDERS = ("gpt", "claude", "gemini", "grok")
TEXT = '  작업 "경로"와 \'인용\'\n두 번째 줄  '
AGENT_INPUT = "Input → agent answer".encode()
SHELL_INPUT = "Input → shell".encode()
SWITCH = b"\x1d"
SHELL_PREFIX = f"{pwd.getpwuid(os.getuid()).pw_name}@{socket.gethostname().split('.')[0]}:"
COLORED_PS1 = r"outer:\[\e[38;5;39m\]\w\[\e[0m\]> "


def bash_directory(directory):
    try:
        return Path("~") / directory.relative_to(Path.home())
    except ValueError:
        return directory


def colored_prompt(directory):
    return f"outer:\x1b[38;5;39m{bash_directory(directory)}\x1b[0m> ".encode()


class Terminal:
    def __init__(self, suite, args, case, bash_integration=False):
        self.directory = suite.root / "workspace"
        self.directory.mkdir(exist_ok=True)
        (self.directory / "subdir").mkdir(exist_ok=True)
        if bash_integration:
            (self.directory / "target ' directory").mkdir(exist_ok=True)
        if case == "interactive-codex":
            (self.directory / "ocr").mkdir(exist_ok=True)
        script = self.directory / "invoke"
        setup = 'before=$(stty -g)\n'
        done = 'if test "$before" = "$(stty -g)"; then printf "TTY_RESTORED=%s\\n" "$rc"; fi\n'
        executable = AI
        if bash_integration:
            executable = "ai"
            setup += 'export -n PS1\nsource <(command ai shell-init)\noriginal_bash=$BASHPID\n'
            done += 'if test "$original_bash" = "$BASHPID"; then printf "SAME_BASH=%s\\n" "$PWD"; fi\n'
        script.write_text(setup + shlex.join([executable, *args]) + '\nrc=$?\n' + done)
        env = dict(suite.env, MOMOSE_TEST_CASE=case, TERM="xterm-256color",
                   PS1=COLORED_PS1 if bash_integration else "outer> ",
                   INPUTRC="/dev/null", HISTFILE="/dev/null")
        self.outer_prefix = b"outer:" if bash_integration else b"outer> "
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(self.directory)
            os.execve("/bin/bash", ["bash", "--noprofile", "--norc", "-i"], env)
        suite.addCleanup(self.close)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 150, 0, 0))
        self.output = bytearray()
        self.wait(colored_prompt(self.directory) if bash_integration else self.outer_prefix)
        self.send(b". ./invoke\r")

    def send(self, keys):
        os.write(self.fd, keys)

    def shell_prompt(self):
        sigil = "#" if os.geteuid() == 0 else "$"
        return f"{SHELL_PREFIX}{bash_directory(self.directory)}{sigil} ".encode()

    def read(self, seconds):
        if not select.select([self.fd], [], [], seconds)[0]:
            return
        try:
            data = os.read(self.fd, 65536)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            data = b""
        if not data:
            raise AssertionError(f"PTY closed: {self.output.decode(errors='replace')}")
        self.output.extend(data)

    def wait(self, pattern, after=0, timeout=9):
        deadline = time.monotonic() + timeout
        while (pos := self.output.find(pattern, after)) < 0:
            if time.monotonic() >= deadline:
                raise AssertionError(f"Missing {pattern!r}: {self.output.decode(errors='replace')}")
            self.read(.05)
        return pos + len(pattern)

    def finish(self, code=0):
        restored = self.wait(f"TTY_RESTORED={code}\r\n".encode())
        self.wait(self.outer_prefix, after=restored)

    def close(self):
        if self.fd is None:
            return
        os.close(self.fd)
        self.fd = None
        try:
            os.kill(self.pid, signal.SIGHUP)
        except ProcessLookupError:
            pass
        os.waitpid(self.pid, 0)


class Cli(unittest.TestCase):
    def setUp(self):
        # Never write test credentials to the developer's login keyring.
        try:
            keys = ctypes.CDLL("libkeyutils.so.1")
        except OSError:
            keys = None
        if keys is not None and keys.keyctl_join_session_keyring(None) < 0:
            keys = None
        if self._testMethodName.startswith("test_sudo_") and keys is None:
            self.skipTest("Cannot create a private test keyring")
        temp = tempfile.TemporaryDirectory(prefix="momose-pty-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for executable in ("codex", "claude", "agy", "grok"):
            (self.bin / executable).symlink_to(FAKE)
        (self.bin / "ai").symlink_to(AI)
        self.env = dict(os.environ, PATH=f"{self.bin}:/usr/bin:/bin",
                        XDG_CONFIG_HOME=str(self.root / "config"),
                        MOMOSE_TEST_STATE=str(self.root))
        self.default = self.root / "config" / "momose-ai" / "default-provider"

    def log(self):
        path = self.root / "calls.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def invoke(self, *args, case="pwd", code=0):
        process = subprocess.run([AI, *args], capture_output=True, text=True, timeout=8,
                                 env=dict(self.env, MOMOSE_TEST_CASE=case))
        self.assertEqual(process.returncode, code, (process.stdout, process.stderr))
        return process

    def terminal(self, *args, case="pwd", bash_integration=False):
        return Terminal(self, args, case, bash_integration)

    def local_server(self, respond):
        requests = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append((self.path, self.headers.get("Authorization"), request))
                status, response = respond(len(requests) - 1)
                if response is None:
                    return
                body = json.dumps(response).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)

        def start():
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(thread.join)
            self.addCleanup(server.shutdown)

        return f"http://127.0.0.1:{server.server_port}/v1", requests, start

    def test_parser_and_existing_commands(self):
        self.assertIn("Hello, world!", self.invoke("hello").stdout)
        self.assertIn("Hello, Rust!", self.invoke("hello", "Rust").stdout)
        self.assertIn("Usage: ai hello", self.invoke("help", "hello").stdout)
        self.assertIn("login", self.invoke("auth", "--help").stdout)
        self.assertIn("enable", self.invoke("help", "sudo").stdout)
        self.assertIn("--prompt", self.invoke("--help").stdout)
        self.assertIn("builtin cd", self.invoke("shell-init").stdout)
        self.assertIn("0.1.0", self.invoke("--version").stdout)
        for args in [
            (), ("-p",), ("-g", " "), ("--prompt", ""), ("-p", "one", "--goal", "two"),
            ("--provider", "unknown", "-p", "test"), ("auth", "login", "unknown"),
            ("auth", "login", "gpt", "-p", "test"), ("hello", "-p", "test"),
            ("--provider", "gpt"), ("-p", "one", "--prompt", "two"),
            ("sudo", "set", "extra"), ("sudo", "enable", "--yes"),
        ]:
            with self.subTest(args=args):
                self.assertIn("Usage: ai", self.invoke(*args, code=2).stderr)
        self.assertEqual(self.log(), [])

    def sudo_prompt(self, action):
        terminal = self.terminal("sudo", action)
        end = terminal.wait("경고 / WARNING".encode())
        terminal.wait("기본값 취소] > ".encode(), after=end)
        self.assertIn("관리자 권한".encode(), terminal.output)
        self.assertNotIn(AGENT_INPUT, terminal.output)
        return terminal

    def set_password(self, password, confirmation=None):
        terminal = self.sudo_prompt("set")
        terminal.send(b"yes\r")
        terminal.wait("sudo 비밀번호 > ".encode())
        terminal.send(password + b"\r")
        terminal.wait("비밀번호 확인 > ".encode())
        terminal.send((password if confirmation is None else confirmation) + b"\r")
        terminal.finish(0 if confirmation is None else 1)
        self.assertNotIn(password, terminal.output)
        terminal.close()

    def test_sudo_confirmation_and_cancellation(self):
        for action in ("set", "enable"):
            terminal = self.sudo_prompt(action)
            terminal.send(b"\r")
            terminal.finish(1)
            terminal.close()
        terminal = self.sudo_prompt("set")
        terminal.send(b"yes\r")
        terminal.wait("sudo 비밀번호 > ".encode())
        terminal.send(b"discarded-input\x03")
        terminal.finish(130)
        self.assertNotIn(b"discarded-input", terminal.output)
        terminal.close()
        self.set_password(b"test-mismatch", b"different")
        terminal = self.sudo_prompt("enable")
        terminal.send(b"yes\r")
        terminal.finish(1)
        self.assertIn(b"ai sudo set", terminal.output)
        self.assertIn("password unset", self.invoke("sudo", "status").stdout)
        self.assertEqual(self.log(), [])

    def test_sudo_settings_and_keyring_isolation(self):
        def status():
            return self.invoke("sudo", "status").stdout

        secret = "dummy '$! 한글".encode()
        self.set_password(secret)
        self.assertIn("disabled (password set)", status())
        terminal = self.terminal("--provider", "gpt", "-p", "check", case="sudo-isolation")
        terminal.finish()
        self.assertNotIn(secret, terminal.output)
        self.assertIn(["gpt", "shell-output", "Automatic sudo disabled (password unset)\n"], self.log())
        terminal.close()

        # Do not run an enabled session against the host's real sudo.
        for change in ("replace", "disable"):
            terminal = self.sudo_prompt("enable")
            terminal.send(b"yes\r")
            terminal.finish()
            terminal.close()
            self.assertIn("enabled (password set)", status())
            if change == "replace":
                self.set_password(b"replacement-credential")
            else:
                self.invoke("sudo", "disable")
            self.assertIn("disabled (password set)", status())
        self.invoke("sudo", "clear")
        self.assertIn("disabled (password unset)", status())
        for path in self.root.rglob("*"):
            if path.is_file() and not path.is_symlink():
                self.assertNotIn(secret, path.read_bytes())

    def test_auth_all_providers_and_default_selection(self):
        for provider in ("claude", "gpt", "gemini", "grok"):
            with self.subTest(provider=provider):
                self.invoke("auth", "login", provider)
                self.assertEqual(self.default.read_text(), "claude\n")
        default = self.terminal("-p", "default", case="immediate")
        default.finish()
        default.close()
        override = self.terminal("--prompt", "override", "--provider", "gpt", case="immediate")
        override.finish()
        override.close()
        self.assertIn(["claude", "prompt", "default"], self.log())
        self.assertIn(["gpt", "prompt", "override"], self.log())

        logout = self.terminal("auth", "logout", "gemini")
        logout.finish()
        logout.close()
        self.assertIn(["gemini", "logout", "/logout"], self.log())
        self.assertEqual(self.default.read_text(), "claude\n")
        for provider in ("gpt", "grok", "claude"):
            self.invoke("auth", "logout", provider)
            self.assertIn([provider, "logout"], self.log())
        self.assertFalse(self.default.exists())
        self.assertIn("Choose a provider", self.invoke("-p", "test", code=1).stderr)
        self.invoke("auth", "login", "grok")
        self.assertEqual(self.default.read_text(), "grok\n")

    def test_failed_and_unconfirmed_auth_preserve_settings(self):
        self.invoke("auth", "login", "gpt", code=1, case="auth-no-confirm")
        self.assertFalse(self.default.exists())
        self.invoke("auth", "login", "gpt")
        self.invoke("auth", "logout", "gpt", code=1, case="auth-no-confirm")
        self.assertEqual(self.default.read_text(), "gpt\n")
        self.invoke("auth", "logout", "gpt", code=1, case="auth-failure")
        self.assertEqual(self.default.read_text(), "gpt\n")
        (self.bin / "grok").unlink()
        result = self.invoke("auth", "login", "grok", code=1)
        self.assertIn("grok: install the official grok CLI", result.stderr)

    def test_default_provider_can_be_changed_without_authentication(self):
        self.assertEqual(self.invoke("default").stdout, "No default provider is set\n")
        for provider in ("gpt", "local", "grok"):
            self.assertEqual(self.invoke("default", provider).stdout, provider + "\n")
            self.assertEqual(self.invoke("default").stdout, provider + "\n")
        self.assertEqual(self.default.read_text(), "grok\n")
        self.assertEqual(self.log(), [])
        self.assertIn("Usage: ai", self.invoke("default", "unknown", code=2).stderr)
        self.assertIn("Usage: ai", self.invoke("auth", "login", "local", code=2).stderr)
        result = self.invoke("--provider", "local", "-g", "test", code=1)
        self.assertIn("Use -p with the local provider", result.stderr)
        terminal = self.terminal("-p", "use the selected default", case="immediate")
        terminal.finish()
        self.assertIn(["grok", "prompt", "use the selected default"], self.log())

    def test_local_model_receives_question_and_shell_results(self):
        def tool(call_id, name, args):
            return {"id": call_id, "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)}}

        messages = [
            {"tool_calls": [tool("ask", "ask_user", {"question": "진행할까요?", "options": ["A", "B"]})],
             "content": None, "reasoning": "Ask before running the command."},
            {"tool_calls": [tool("shell", "run_shell", {"command": "pwd"})], "content": None},
            {"content": "LOCAL_MODEL_FINISHED"},
        ]

        def respond(index):
            message = messages[index]
            return 200, {"choices": [{"message": message,
                                      "finish_reason": "tool_calls" if "tool_calls" in message else "stop"}]}

        url, requests, serve = self.local_server(respond)
        self.invoke("default", "local")
        self.default.with_name("local.json").write_text(json.dumps({"base_url": url + "/", "model": "saved"}))
        self.env["MOMOSE_AI_LOCAL_API_KEY"] = "test-token"
        terminal = self.terminal("--model", "selected", "-p", TEXT)
        serve()
        after = terminal.wait(AGENT_INPUT)
        self.assertIn("진행할까요?".encode(), terminal.output)
        terminal.send(b"2\r")
        terminal.wait(terminal.shell_prompt() + b"pwd\r\n", after=after)
        terminal.finish()
        self.assertIn(b"LOCAL_MODEL_FINISHED", terminal.output)
        self.assertEqual(len(requests), 3)
        for path, authorization, request in requests:
            self.assertEqual(path, "/v1/chat/completions")
            self.assertEqual(authorization, "Bearer test-token")
            self.assertEqual(request["model"], "selected")
            self.assertEqual(request["messages"][1], {"role": "user", "content": TEXT})
            self.assertEqual([entry["function"]["name"] for entry in request["tools"]],
                             ["run_shell", "ask_user"])
        ask_result = requests[1][2]["messages"][-1]
        self.assertEqual(ask_result["tool_call_id"], "ask")
        self.assertEqual(json.loads(ask_result["content"]), {"answer": "B"})
        self.assertEqual(requests[1][2]["messages"][-2]["reasoning"], messages[0]["reasoning"])
        shell_result = requests[2][2]["messages"][-1]
        self.assertEqual(shell_result["tool_call_id"], "shell")
        self.assertEqual(json.loads(shell_result["content"]),
                         {"exit_status": 0, "output": str(terminal.directory) + "\n"})

    def test_local_cancellation_while_waiting_for_http(self):
        started, release = threading.Event(), threading.Event()

        def respond(_index):
            started.set()
            release.wait(9)
            return 200, None

        url, _, serve = self.local_server(respond)
        terminal = self.terminal("--provider", "local", "--base-url", url, "--model", "test", "-p", "wait")
        serve()
        self.addCleanup(release.set)
        self.assertTrue(started.wait(8))
        terminal.send(b"\x03")
        terminal.finish(130)
        self.assertIn(b"[ai] Cancelled", terminal.output)

    def test_local_reports_server_errors(self):
        url, _, serve = self.local_server(lambda _: (404, {"error": {"message": "Model not found"}}))
        terminal = self.terminal("--provider", "local", "--base-url", url, "--model", "unknown", "-p", "test")
        serve()
        terminal.finish(1)
        self.assertIn(b"404 Not Found: Model not found", terminal.output)

    def test_four_provider_prompts_and_goals_preserve_text(self):
        for provider in PROVIDERS:
            for flag, mode in (("--prompt", "prompt"), ("--goal", "goal")):
                with self.subTest(provider=provider, flag=flag):
                    offset = len(self.log())
                    terminal = self.terminal("--provider", provider, flag, TEXT, case="question")
                    end = terminal.wait(AGENT_INPUT)
                    self.assertIn("작업 경로?".encode(), terminal.output)
                    self.assertIn(b"1. /var/tmp", terminal.output)
                    time.sleep(.10)
                    self.assertFalse(any(entry[1] == "agent-answer" for entry in self.log()[offset:]))
                    terminal.send(b"2\r")
                    terminal.wait(b"\r/tmp\r\n", after=end)
                    terminal.finish()
                    terminal.close()
                    self.assertIn([provider, mode, TEXT], self.log())
                    self.assertIn([provider, "agent-answer", "/tmp"], self.log())

    def test_relative_pwd_runs_in_the_visible_shell(self):
        terminal = self.terminal("--provider", "gpt", "-p", "pwd를 실행해")
        terminal.finish()
        directory = str(terminal.directory).encode()
        echoed = terminal.output.find(terminal.shell_prompt() + b"pwd\r\n")
        printed = terminal.output.find(b"\r" + directory + b"\r\n")
        self.assertGreaterEqual(echoed, 0)
        self.assertGreater(printed, echoed)
        self.assertIn(["gpt", "shell-output", str(terminal.directory) + "\n"], self.log())

    def test_agent_types_commands_at_the_shell_prompt_and_hands_input_to_codex(self):
        terminal = self.terminal("--provider", "gpt", "-p", "ocr을 다루는 폴더를 찾아서 codex를 실행해.",
                                 case="interactive-codex")
        prompt = terminal.shell_prompt()
        end = terminal.wait(prompt + b"find . -type d -name ocr\r\n")
        end = terminal.wait(b"\r./ocr\r\n", after=end)
        end = terminal.wait(prompt + b"cd ocr && codex\r\n", after=end)
        terminal.wait(b"nested-codex> ", after=end)
        self.assertNotIn(b"TTY_RESTORED=", terminal.output)
        terminal.send(b"/exit\r")
        terminal.finish()
        self.assertNotIn("실행하겠습니다".encode(), terminal.output)
        self.assertNotIn("이동하겠습니다".encode(), terminal.output)
        self.assertIn(["gpt", "interactive-codex-cwd", str(terminal.directory / "ocr")], self.log())
        self.assertIn(["gpt", "interactive-codex-input", "/exit"], self.log())

    def test_text_reply_appears_on_its_own_line(self):
        terminal = self.terminal("--provider", "gpt", "-p", "explain", case="text-only")
        terminal.finish()
        self.assertIn(b"\r\nTEXT_REPLY\r\n", terminal.output)
        self.assertNotIn(terminal.shell_prompt() + b"TEXT_REPLY", terminal.output)

    def test_navigation_returns_directly_to_the_calling_bash_in_the_new_directory(self):
        terminal = self.terminal("--provider", "gpt", "-p", "새 폴더로 이동해",
                                 case="navigate", bash_integration=True)
        target = terminal.directory / "target ' directory"
        terminal.wait(f"SAME_BASH={target}\r\n".encode())
        terminal.finish()
        self.assertIn(colored_prompt(terminal.directory) + b"cd -- ", terminal.output)
        terminal.wait(colored_prompt(target))
        for message in (b"[ai] gpt prompt", b"[ai] Completed", "이동했습니다".encode()):
            self.assertNotIn(message, terminal.output)
        self.assertIn(["gpt", "navigation", "turn/interrupt"], self.log())

    def test_interactive_ssh_returns_to_the_calling_bash_without_a_summary(self):
        (self.bin / "ssh").symlink_to(FAKE)
        for case, code in [("ssh-handoff", 0), ("ssh-handoff-failed", 37)]:
            with self.subTest(case=case):
                terminal = self.terminal("--provider", "gpt", "-p", "ssh로 ssh-test.invalid에 연결해",
                                         case=case, bash_integration=True)
                terminal.wait(b"ssh-test.invalid> ")
                terminal.send(b"exit\r")
                end = terminal.wait(b"Connection to ssh-test.invalid closed.\r\n")
                terminal.finish(code)
                after_ssh = terminal.output[end:]
                self.assertEqual(after_ssh.count(colored_prompt(terminal.directory)), 1)
                self.assertNotIn(b"[ai] Completed", after_ssh)
                self.assertNotIn("SSH 세션이 종료".encode(), after_ssh)
                self.assertIn(["ssh", "remote-input", "exit"], self.log())
                terminal.send(b"printf 'LOCAL_SHELL_READY\\n'\r")
                terminal.wait(b"LOCAL_SHELL_READY\r\n", after=end)
                terminal.close()

    def test_normal_shell_tasks_keep_their_text_and_final_directory(self):
        terminal = self.terminal("--provider", "gpt", "-p", "move and answer", case="generic-cd",
                                 bash_integration=True)
        target = terminal.directory / "subdir"
        terminal.wait(f"SAME_BASH={target}\r\n".encode())
        terminal.finish()
        self.assertIn(b"\r\nTEXT_REPLY\r\n", terminal.output)

    def test_cancellation_preserves_the_calling_directory(self):
        terminal = self.terminal("--provider", "gpt", "-p", "move and wait", case="cancel-after-cd",
                                 bash_integration=True)
        terminal.wait(b"\rWAITING_IN_SUBDIR\r\n")
        terminal.send(b"\x03")
        terminal.wait(f"SAME_BASH={terminal.directory}\r\n".encode())
        terminal.finish(130)

    def test_native_gemini_choices_and_free_text(self):
        for reply, expected in [(b"2", {"q1": "2"}), (b"/other path", {"q1_other": "/other path"})]:
            terminal = self.terminal("--provider", "gemini", "-p", "ask", case="acp-form")
            terminal.wait(AGENT_INPUT)
            self.assertIn(b"2. /var/tmp", terminal.output)
            terminal.send(reply + b"\r")
            terminal.finish()
            terminal.close()
            self.assertIn(["gemini", "form-content", expected], self.log())

    def test_native_question_and_manual_shell_routing(self):
        terminal = self.terminal("--provider", "gpt", "-p", "작업 경로를 먼저 물어봐", case="native-question")
        end = terminal.wait(AGENT_INPUT)
        terminal.send(SWITCH)
        end = terminal.wait(SHELL_INPUT, after=end)
        terminal.send(b"printf 'MANUAL_ONLY\\n'\r")
        end = terminal.wait(b"\rMANUAL_ONLY\r\n", after=end)
        self.assertFalse(any(entry[1] == "agent-answer" for entry in self.log()))
        terminal.send(SWITCH)
        end = terminal.wait(AGENT_INPUT, after=end)
        terminal.send(b"1\r")
        prompt = terminal.shell_prompt()
        end = terminal.wait(prompt + b"printf '%s\\n' /var/tmp\r\n", after=end)
        terminal.wait(b"\r/var/tmp\r\n", after=end)
        terminal.finish()
        self.assertIn(["gpt", "agent-answer", "/var/tmp"], self.log())

    def test_running_shell_and_agent_question_keep_separate_keys(self):
        terminal = self.terminal("--provider", "gpt", "-g", "ask while installing", case="overlap")
        end = terminal.wait(b"\rINSTALLER_READY\r\n")
        end = terminal.wait(b"Input \xe2\x86\x92 shell (Ctrl+] for the agent question)", after=end)
        terminal.send(SWITCH)
        end = terminal.wait(AGENT_INPUT, after=end)
        terminal.send(b"2\r")
        end = terminal.wait(SHELL_INPUT, after=end)
        terminal.send(b"y\r")
        terminal.wait(b"\r\nSHELL_ANSWER=y\r\n", after=end)
        terminal.finish()
        self.assertIn(["gpt", "agent-answer", "beta"], self.log())

    def test_shell_persists_and_reports_exit_status(self):
        terminal = self.terminal("--provider", "claude", "-p", "work", case="persistent")
        terminal.finish()
        value = str(terminal.directory / "subdir") + "=hello world\n"
        self.assertIn(["claude", "shell-output", value], self.log())

    def test_command_timeout_preserves_output_and_the_bash_session(self):
        terminal = self.terminal("--provider", "gpt", "-p", "search", case="search-timeout")
        partial = terminal.wait(b"\rSEARCH_PARTIAL\r\n")
        terminal.wait(b"[ai] Command timed out after 1s", after=partial)
        terminal.finish()
        self.assertEqual(terminal.output.count(b"[ai] Command timed out"), 2)
        self.assertIn(["gpt", "shell-output", str(terminal.directory / "subdir") + "\n"], self.log())

    def test_recursive_search_is_bounded_when_timeout_is_omitted(self):
        terminal = self.terminal("--provider", "gpt", "-p", "locate voucher files",
                                 case="automatic-search-timeout", bash_integration=True)
        candidate = terminal.wait(b"./voucher-audit\r\n")
        terminal.wait(b"[ai] Search timed out after 15s", after=candidate, timeout=22)
        target = terminal.directory / "voucher-audit"
        terminal.wait(f"SAME_BASH={target}\r\n".encode())
        terminal.finish()
        self.assertIn(["gpt", "shell-output", str(target) + "\n"], self.log())

    def test_cancellation_restores_terminal_and_kills_jobs(self):
        terminal = self.terminal("--provider", "gemini", "-p", "wait for my answer", case="waiting-cancel")
        terminal.wait(AGENT_INPUT)
        terminal.send(b"\x03")
        terminal.wait(b"[ai] Cancelled")
        terminal.finish(130)
        terminal.close()
        self.assertFalse(any(entry[1] == "agent-answer" for entry in self.log()))

        terminal = self.terminal("--provider", "gpt", "-p", "run a process", case="job-cancel")
        jobfile = terminal.directory / "long-job"
        deadline = time.monotonic() + 6
        while not jobfile.exists() or not jobfile.stat().st_size:
            terminal.read(.02)
            self.assertLess(time.monotonic(), deadline)
        child = int(jobfile.read_text())
        terminal.wait(b"\x1b[?1003;1004;1006h")
        terminal.send(b"\x03")
        terminal.finish(130)
        for mode in (1000, 1002, 1003, 1004, 1006, 1049):
            self.assertIn(f"\x1b[?{mode}l".encode(), terminal.output)
        self.assertEqual(terminal.output.count(b"\x1b[?1005l"), 1)
        stat = Path(f"/proc/{child}/stat")
        try:
            self.assertEqual(stat.read_text().rsplit(")", 1)[1].split()[0], "Z")
        except FileNotFoundError:
            pass

    def test_provider_failures_and_unsupported_goals(self):
        for provider, case, code in (("gpt", "child-failure", 1), ("claude", "unsupported", 1),
                                     ("grok", "unsupported", 1), ("gemini", "unsupported", 1),
                                     ("gpt", "unsupported", 1), ("gpt", "late-failure", 1)):
            with self.subTest(provider=provider, case=case):
                terminal = self.terminal("--provider", provider, "-g", "test", case=case)
                terminal.finish(code)
                self.assertIn(f"ai: {provider} session failed".encode(), terminal.output)
                if case == "unsupported":
                    self.assertRegex(terminal.output.decode(), r"/goal|thread/goal/set")
                terminal.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
