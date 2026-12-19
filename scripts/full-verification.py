#!/usr/bin/env python3
"""Comprehensive Ryugu verification with local mocks.

External systems are replaced at their process boundaries:
- Claude Code: a fake `claude` executable used through the real
  claude-manager / claude-worker wrappers and PermissionRequest hook.
- Rex: scripts/fake-rex.sh.
- SSH/remote hosts and remote GUI: covered by the existing fake-SSH
  E2E scripts, which scripts/full-verification.sh runs alongside this.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "debug"
CLI = BIN / "ryugu-cli"
DAEMON = BIN / "ryugu-daemon"

checks: list[str] = []


def check(name: str, condition: bool, detail: object = "") -> None:
    if not condition:
        raise AssertionError(f"{name} failed: {detail!r}")
    checks.append(name)
    print(f"PASS {name}")


class Harness:
    def __init__(self) -> None:
        self.state = Path(tempfile.mkdtemp(prefix="ryugu-full."))
        self.home = self.state / "home"
        self.bin = self.state / "bin"
        self.repo_parent = self.state / "src"
        self.repo = self.repo_parent / "app"
        self.socket = self.state / "ryugu.sock"
        self.daemon: subprocess.Popen[str] | None = None
        self.env = os.environ.copy()
        self.env.update(
            {
                "HOME": str(self.home),
                # The fake claude writes transcripts under HOME/.claude.
                "CLAUDE_CONFIG_DIR": "",
                "RYUGU_STATE_DIR": str(self.state),
                "RYUGU_SOCKET": str(self.socket),
                "FAKE_REX_STATE": str(self.state / "fake-rex"),
                "FAKE_REX_LOG": str(self.state / "fake-rex.log"),
                "PATH": f"{self.bin}:{BIN}:{os.environ['PATH']}",
            }
        )

    def run(
        self,
        args: list[str],
        *,
        check_rc: bool = True,
        timeout: int = 60,
        env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        result = subprocess.run(
            args,
            cwd=ROOT,
            env=env or self.env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
        if check_rc and result.returncode != 0:
            raise AssertionError(
                f"command failed {args!r}\nstdout={result.stdout}\nstderr={result.stderr}"
            )
        return result

    def cli(self, *args: str, timeout: int = 60) -> str:
        return self.run([str(CLI), *args], timeout=timeout).stdout.strip()

    def ipc(self, method: str, params: dict | None = None) -> dict:
        token = (self.state / "operator.token").read_text().strip()
        request = {
            "protocol_version": 1,
            "request_id": f"full-{time.time_ns()}",
            "method": method,
            "params": params or {},
            "auth": {"role": "operator", "token": token},
        }
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(20)
            sock.connect(str(self.socket))
            sock.sendall((json.dumps(request) + "\n").encode())
            data = b""
            while not data.endswith(b"\n"):
                chunk = sock.recv(65536)
                if not chunk:
                    break
                data += chunk
        response = json.loads(data)
        if "error" in response:
            raise AssertionError(f"IPC {method} failed: {response['error']}")
        return response["result"]

    def snapshot(self) -> dict:
        return self.ipc("snapshot")

    def wait_for(self, description: str, predicate, timeout: float = 30):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            last = predicate()
            if last:
                return last
            time.sleep(0.2)
        raise AssertionError(f"timed out waiting for {description}; last={last!r}")

    def task(self, task_id: str) -> dict:
        return next(t for t in self.snapshot()["tasks"] if t["task_id"] == task_id)

    def wait_task_status(self, task_id: str, status: str) -> dict:
        return self.wait_for(
            f"task {task_id} -> {status}",
            lambda: (t if (t := self.task(task_id))["status"] == status else None),
        )

    def answer_next(self, kind: str, answer: dict) -> dict:
        item = self.wait_for(
            f"{kind} inbox item",
            lambda: next(
                (i for i in self.snapshot()["inbox"] if i["kind"] == kind), None
            ),
        )
        if "decision" in answer:
            self.cli(
                "answer",
                "--request",
                item["request_id"],
                "--revision",
                str(item["revision"]),
                "--decision",
                answer["decision"],
            )
        else:
            self.cli(
                "answer",
                "--request",
                item["request_id"],
                "--revision",
                str(item["revision"]),
                "--text",
                answer["text"],
            )
        return item

    def complete_mock_worker(self, task_id: str) -> dict:
        self.answer_next("permission", {"decision": "allow"})
        self.answer_next("question", {"text": "mock answer"})
        return self.wait_task_status(task_id, "done")

    def start_daemon(self) -> None:
        self.socket.unlink(missing_ok=True)
        log = open(self.state / "daemon.log", "a", encoding="utf-8")
        self.daemon = subprocess.Popen(
            [
                str(DAEMON),
                "--state-dir",
                str(self.state),
                "--socket",
                str(self.socket),
                "--backend",
                "rex",
                "--rex-bin",
                str(ROOT / "scripts" / "fake-rex.sh"),
                "--allowed-root",
                str(self.repo_parent),
                "--manager-cmd-json",
                json.dumps([str(CLI), "claude-manager"]),
                "--worker-cmd-json",
                json.dumps([str(CLI), "claude-worker"]),
            ],
            cwd=ROOT,
            env=self.env,
            stdout=log,
            stderr=log,
            text=True,
        )
        self.wait_for("daemon socket", lambda: self.socket.exists(), timeout=10)

    def stop_daemon(self) -> None:
        if self.daemon and self.daemon.poll() is None:
            self.daemon.terminate()
            try:
                self.daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.daemon.kill()
                self.daemon.wait(timeout=5)
        self.daemon = None

    def setup(self) -> None:
        (self.home / ".config" / "ryugu").mkdir(parents=True)
        (self.home / ".config" / "ryugu" / "config.json").write_text(
            json.dumps({"sidecar_cmds": {"mock-tests": ["sh", "-c", "echo manager-sidecar"]}})
        )
        self.bin.mkdir(parents=True)
        self.repo.mkdir(parents=True)
        self.run(["git", "init", "-q", str(self.repo)])
        (self.repo / "README.md").write_text("mock repo\n")
        self.run(["git", "-C", str(self.repo), "add", "README.md"])
        self.run(
            [
                "git",
                "-C",
                str(self.repo),
                "-c",
                "user.name=Ryugu Test",
                "-c",
                "user.email=ryugu@example.invalid",
                "commit",
                "-qm",
                "init",
            ]
        )
        (self.home / ".config" / "ryugu" / "claude-settings.json").write_text("{}\n")
        for name, target in [
            ("ryugu-cli", CLI),
            ("rex", ROOT / "scripts" / "fake-rex.sh"),
        ]:
            (self.bin / name).symlink_to(target)
        fake_claude = self.bin / "claude"
        fake_claude.write_text(FAKE_CLAUDE)
        fake_claude.chmod(0o755)


FAKE_CLAUDE = r'''#!/usr/bin/env python3
import json
import os
import subprocess
import sys
from pathlib import Path

args = sys.argv[1:]
prompt = ""
for arg in args:
    if arg.startswith(("You are the user's Chief of Staff", "You are a Ryugu worker")):
        prompt = arg
        break

if prompt.startswith("You are the user's Chief of Staff") and "Input JSON:\n" in prompt:
    raw = prompt.split("Input JSON:\n", 1)[1].split("\n\nReply with ONLY", 1)[0]
    data = json.loads(raw)
    body = data["current_turn"]["body"]
    tasks = data.get("tasks") or []
    workers = data.get("workers") or []
    latest_task = tasks[-1]["task_id"] if tasks else ""
    latest_worker = workers[-1]["worker_id"] if workers else ""
    actions = []
    if body == "mock todo":
        actions = [{"type": "add_todo", "title": "Manager reminder"}]
    elif "mock enqueue" in body:
        actions = [{
            "type": "enqueue",
            "title": "Haskell fibonacci",
            "brief": "Create Fib.hs and report the result.",
            "worker_name": "haskell-fibonacci",
            "keep_worker": True,
        }]
    elif "previous code" in body:
        assert tasks[-1]["changed_files"] == "ryugu-result.txt"
        assert tasks[-1]["tests_run"] == "mock tests passed"
        assert tasks[-1]["open_issues"] == "none"
        actions = [{
            "type": "enqueue",
            "title": "Report the full Haskell fibonacci source code",
            "brief": "Report the code created by the previous task.",
            "continuation_of_task_id": latest_task,
        }]
    elif "DETAIL custom" in body:
        actions = [{"type": "detail_config", "sections": ["result", "summary", "brief"]}]
    elif "DETAIL reset" in body:
        actions = [{"type": "detail_config", "reset": True}]
    elif "mock schedule disable" in body:
        actions = [{"type": "schedule_op", "op": "disable", "schedule_id": data["schedules"][-1]["schedule_id"]}]
    elif "mock schedule enable" in body:
        actions = [{"type": "schedule_op", "op": "enable", "schedule_id": data["schedules"][-1]["schedule_id"]}]
    elif "mock schedule delete" in body:
        actions = [{"type": "schedule_op", "op": "delete", "schedule_id": data["schedules"][-1]["schedule_id"]}]
    elif "mock schedule" in body:
        actions = [{
            "type": "schedule",
            "title": "mock scheduled check",
            "brief": "scheduled mock",
            "kind": "interval",
            "interval_secs": 3600,
        }]
    elif "mock limit" in body:
        actions = [{"type": "limit", "limit": 3}]
    elif "mock pause" in body:
        actions = [{"type": "pause", "paused": True}]
    elif "mock resume scheduler" in body:
        actions = [{"type": "pause", "paused": False}]
    elif "mock task priority" in body:
        actions = [{"type": "task_op", "op": "priority", "priority": tasks[-1]["priority"] + 7, "task_id": latest_task}]
    elif "mock task archive" in body:
        actions = [{"type": "task_op", "op": "archive", "task_id": latest_task}]
    elif "mock task restore" in body:
        target = next(t for t in data["archived_tasks"] if t["title"] == "manager ops task")
        actions = [{"type": "task_op", "op": "restore", "task_id": target["task_id"]}]
    elif "mock task hold" in body:
        actions = [{"type": "task_op", "op": "hold", "task_id": latest_task}]
    elif "mock task resume" in body:
        actions = [{"type": "task_op", "op": "resume", "task_id": latest_task}]
    elif "mock task cancel" in body:
        actions = [{"type": "task_op", "op": "cancel", "task_id": latest_task}]
    elif "mock task retry" in body:
        actions = [{"type": "task_op", "op": "retry", "task_id": latest_task}]
    elif "mock sidecar close" in body:
        block_id = ""
        for worker in workers:
            for block in worker.get("blocks") or []:
                if block.get("kind") == "sidecar":
                    block_id = block["block_id"]
        actions = [{"type": "sidecar_op", "op": "close", "block_id": block_id}]
    elif "mock placement selector" in body:
        actions = [{
            "type": "enqueue",
            "title": "placement selector task",
            "brief": "placement selector task",
            "worker_name": "placement-check",
            "host": "build",
        }]
    elif "mock arbitrary worker command" in body:
        actions = [{
            "type": "enqueue",
            "title": "must not run",
            "brief": "must not run",
            "worker_name": "must-not-run",
            "worker_cmd": ["sh", "-lc", "echo arbitrary"],
        }]
    elif "mock arbitrary sidecar command" in body:
        actions = [{
            "type": "sidecar",
            "worker_id": latest_worker,
            "name": "must-not-run",
            "command": "echo arbitrary",
        }]
    elif "mock sidecar" in body:
        actions = [{
            "type": "sidecar",
            "worker_id": latest_worker,
            "preset": "mock-tests",
        }]
    elif "mock adopt" in body:
        actions = [{"type": "adopt", "session": "manual-full", "name": "manual-full", "host": "local"}]
    elif "mock handoff" in body:
        actions = [{"type": "handoff", "worker_id": latest_worker}]
    elif "mock reset" in body:
        actions = [{"type": "reset", "body": "mock reset done"}]
    else:
        actions = [{"type": "reply", "body": f"mock manager reply: {body}"}]
    for action in actions:
        print(json.dumps(action, ensure_ascii=False))
    raise SystemExit(0)

def transcript(*entries):
    """Append to the Claude Code transcript of this session, as Claude Code does."""
    flag = next((a for a in ("--session-id", "--resume") if a in args), None)
    if flag is None:
        return
    session = args[args.index(flag) + 1]
    project = "".join(c if c.isalnum() else "-" for c in os.getcwd())
    path = Path(os.environ["HOME"]) / ".claude" / "projects" / project / f"{session}.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a") as f:
        for kind, content in entries:
            f.write(json.dumps({
                "type": kind,
                "timestamp": "2026-12-19T10:00:00.000Z",
                "message": {"role": kind, "content": content},
            }) + "\n")

if "You are a Ryugu worker" in prompt:
    transcript(
        ("user", prompt),
        ("assistant", [
            {"type": "text", "text": "mock worker starts"},
            {"type": "tool_use", "id": "t1", "name": "Write", "input": {"file_path": "ryugu-result.txt"}},
        ]),
        ("user", [{"type": "tool_result", "tool_use_id": "t1", "content": "written"}]),
    )
    if "Create Fib.hs and report the result." in prompt:
        subprocess.run(["ryugu-cli","todo-add","--title","Worker reminder"],check=True)
    subprocess.run(["ryugu-cli", "progress", "--state", "busy"], check=True)
    hook = subprocess.run(
        ["ryugu-cli", "permission-hook"],
        input=json.dumps({
            "tool_name": "Write",
            "tool_input": {"file_path": "ryugu-result.txt"},
        }),
        text=True,
        stdout=subprocess.PIPE,
        check=True,
    )
    decision = json.loads(hook.stdout)["hookSpecificOutput"]["decision"]["behavior"]
    if decision != "allow":
        subprocess.run([
            "ryugu-cli", "report-result",
            "--summary", "mock permission denied",
            "--changed", "none",
            "--tests", "mock",
            "--open-issues", "denied",
        ], check=True)
        raise SystemExit(0)
    Path("ryugu-result.txt").write_text("mock claude result\n")
    subprocess.run([
        "ryugu-cli", "ask-human",
        "--kind", "question",
        "--wait",
        "--summary", "mock question",
        "--decision-needed", "Choose mock answer",
        "--background", "full verification",
        "--impact", "worker continues",
        "--recommendation", "answer mock",
    ], check=True, stdout=subprocess.DEVNULL)
    subprocess.run([
        "ryugu-cli", "report-result",
        "--summary", "mock claude completed",
        "--changed", "ryugu-result.txt",
        "--tests", "mock tests passed",
        "--open-issues", "none",
    ], check=True)
    print("mock claude worker done")
    raise SystemExit(0)

print("mock claude")
'''


def main() -> int:
    h = Harness()
    print(f"state: {h.state}")
    try:
        h.setup()
        h.start_daemon()

        check("IPC hello", h.ipc("hello")["backend"] == "rex")
        check("IPC ping", h.ipc("ping")["pong"] is True)
        doctor = h.cli("doctor")
        check("CLI doctor", "daemon_id" in doctor and "PASS" in doctor, doctor)
        check("CLI status", "workers:" in h.cli("status"))
        check("CLI inbox", "inbox: empty" in h.cli("inbox"))
        check("CLI events", h.cli("events", "--since", "0") is not None)

        check(
            "DETAIL config default",
            h.cli("detail-config").startswith("summary,result,brief,attempt"),
        )
        check(
            "DETAIL config CLI custom",
            h.cli("detail-config", "--sections", "result,summary")
            == "result,summary",
        )
        check(
            "DETAIL config CLI reset",
            h.cli("detail-config", "--reset").startswith("summary,result,brief,attempt"),
        )

        h.cli("chat", "--text", "mock todo")
        snap = h.snapshot()
        check("manager TODO without worker", not snap["workers"] and snap["inbox"][0]["payload"]["summary"] == "Manager reminder")
        h.cli("todo-done", "--request", snap["inbox"][0]["request_id"], "--revision", "1")
        h.cli("chat", "--text", "mock enqueue", "--operation-id", "op_full_manager_123")
        snap = h.snapshot()
        check("manager enqueue", len(snap["tasks"]) == 1, snap["tasks"])
        first = snap["tasks"][0]
        check(
            "manager worker naming",
            snap["workers"][0]["title"] == "haskell-fibonacci",
            snap["workers"],
        )
        check(
            "manager operation status",
            h.ipc("operation_status", {"operation_id": "op_full_manager_123"})[
                "found"
            ]
            is True,
        )
        # Capture/send while the mock Claude worker waits for permission.
        permission = h.wait_for(
            "permission card",
            lambda: next(
                (i for i in h.snapshot()["inbox"] if i["kind"] == "permission"), None
            ),
        )
        first = h.task(first["task_id"])
        attempt_id = first["attempt"]["attempt_id"]
        capture = h.ipc(
            "capture_worker",
            {"task_id": first["task_id"], "attempt_id": attempt_id},
        )
        check("terminal capture", "fake screen" in capture["screen"], capture)
        h.ipc(
            "send_worker_input",
            {
                "task_id": first["task_id"],
                "attempt_id": attempt_id,
                "text": "echo from full verification",
            },
        )
        check("terminal send", True)
        target = {"task_id": first["task_id"], "attempt_id": attempt_id}
        for key in ("down", "enter", "escape"):
            h.ipc("send_worker_key", {**target, "key": key})
        sent = [line.split() for line in (h.state / "fake-rex.log").read_text().splitlines()
                if line.startswith("send-key ")]
        check("worker navigation keys", [line[-1] for line in sent[-3:]] == ["down", "enter", "escape"])
        check("keys pinned to worker", all(line[1] == "-s" and line[3] == "-b" and line[4].startswith("agent-")
                                           for line in sent[-3:]))
        for overrides, code in [({"key": "ctrl+c"}, "invalid_argument"),
                                ({"key": "enter", "attempt_id": "old"}, "stale_target"),
                                ({"key": "down", "attempt_id": None}, "invalid_argument")]:
            try:
                h.ipc("send_worker_key", {**target, **overrides})
            except AssertionError as e:
                check("invalid worker key or target rejected", code in str(e))
            else:
                raise AssertionError("accepted invalid terminal key request")
        h.cli(
            "answer",
            "--request",
            permission["request_id"],
            "--revision",
            str(permission["revision"]),
            "--decision",
            "allow",
        )
        check(
            "inbox answer status",
            h.ipc(
                "inbox_answer_status", {"request_id": permission["request_id"]}
            )["status"]
            == "answered",
        )
        h.answer_next("question", {"text": "mock answer"})
        first_done = h.wait_task_status(first["task_id"], "done")
        check("Claude worker + permission hook + question", True)
        h.wait_for("standby", lambda: h.snapshot()["workers"][0]["standby"])
        snap = h.snapshot()
        check("standby releases capacity", snap["reserved_slots"] == 0)
        todo = snap["inbox"][0]
        check("worker TODO survives completion", todo["task_id"] is None and todo["payload"]["summary"] == "Worker reminder")
        h.cli("todo-done", "--request", todo["request_id"], "--revision", "1")
        check(
            "attempt log tail",
            "note" in h.ipc("attempt_log_tail", {"attempt_id": attempt_id}),
        )

        view = json.loads(h.cli("transcript", "--worker", first["worker_id"], "--json"))
        kinds = [e["kind"] for e in view["entries"]]
        check(
            "worker transcript",
            view["available"] and kinds == ["user", "assistant", "tool_use", "tool_result"]
            and view["entries"][2]["summary"] == "ryugu-result.txt"
            and view["tasks"][0]["task_id"] == first["task_id"]
            and "brief" not in view["tasks"][0],
            view,
        )
        more = h.ipc("worker_transcript", {"worker_id": first["worker_id"], "after": view["end"]})
        check("worker transcript has nothing new", more["entries"] == [] and more["end"] == view["end"], more)
        for bad in ({"after": -1}, {"after": "1"}, {"after": 1, "before": 1}, {"history": "no"}):
            try:
                h.ipc("worker_transcript", {"worker_id": first["worker_id"], **bad})
            except AssertionError as e:
                check(f"worker transcript rejects {bad}", "invalid_argument" in str(e))
            else:
                raise AssertionError(f"worker_transcript accepted {bad}")

        h.cli("chat", "--text", "Show the previous code")
        snap = h.snapshot()
        check("continuation creates task", len(snap["tasks"]) == 2, snap["tasks"])
        second = snap["tasks"][-1]
        check(
            "continuation reuses worker",
            second["worker_id"] == first["worker_id"] and len(snap["workers"]) == 1,
            snap["workers"],
        )
        h.complete_mock_worker(second["task_id"])
        h.wait_for("continuation exits", lambda: h.snapshot()["reserved_slots"] == 0)
        check("final continuation ends standby", not h.snapshot()["workers"][0]["standby"])
        more = h.ipc("worker_transcript", {"worker_id": first["worker_id"], "after": view["end"]})
        check(
            "resumed worker appends to its transcript",
            [e["kind"] for e in more["entries"]] == ["user", "assistant", "tool_use", "tool_result"]
            and len(more["tasks"]) == 2,
            more,
        )

        h.cli("chat", "--text", "DETAIL custom")
        check(
            "manager DETAIL custom",
            h.snapshot()["detail_config"]["sections"]
            == ["result", "summary", "brief"],
        )
        h.cli("chat", "--text", "DETAIL reset")
        check(
            "manager DETAIL reset",
            h.snapshot()["detail_config"]["is_default"] is True,
        )

        # Git repo task, diff, and diff comment continuation.
        repo_task = h.cli(
            "enqueue",
            "--title",
            "repo mock task",
            "--brief",
            "write result",
            "--repo",
            str(h.repo),
            "--worker-name",
            "repo-worker",
        )
        h.complete_mock_worker(repo_task)
        repo_worker = h.task(repo_task)["worker_id"]
        diff = h.ipc("worker_diff", {"worker_id": repo_worker})
        check("worker diff", "ryugu-result.txt" in diff["diff"], diff)
        comment = h.ipc(
            "comment_worker",
            {
                "worker_id": repo_worker,
                "body": "Please address this diff comment.",
                "operation_id": "op_full_comment_123",
                "expected_attempt_id": h.task(repo_task)["attempt"]["attempt_id"],
                "expected_fingerprint": diff["fingerprint"],
            },
        )
        check("diff comment enqueue", bool(comment["task_id"]), comment)
        h.complete_mock_worker(comment["task_id"])
        check("diff comment same worker", h.task(comment["task_id"])["worker_id"] == repo_worker)

        # Rename, sidecars through CLI and manager, handoff and adopt.
        h.ipc("rename_worker", {"worker_id": repo_worker, "name": "renamed-worker"})
        check(
            "worker rename",
            any(w["title"] == "renamed-worker" for w in h.snapshot()["workers"]),
        )
        block = h.cli(
            "sidecar",
            "--worker",
            repo_worker,
            "--name",
            "tests",
            "--command",
            "echo cli-sidecar",
        )
        check("sidecar CLI start", block.startswith("block_"), block)
        check("sidecar capture", "fake screen" in h.cli("sidecar-capture", "--block", block))
        h.cli("sidecar-send", "--block", block, "--text", "echo hello")
        check("sidecar send", True)
        h.cli("sidecar-close", "--block", block)
        check("sidecar close", True)
        h.cli("chat", "--text", "mock sidecar")
        check(
            "manager sidecar",
            any(
                b["kind"] == "sidecar" and b["name"] == "mock-tests"
                for w in h.snapshot()["workers"]
                for b in w["blocks"]
            ),
        )
        h.cli("chat", "--text", "mock sidecar close")
        check(
            "manager sidecar close",
            not any(
                b["kind"] == "sidecar" and b["name"] == "mock-tests"
                for w in h.snapshot()["workers"]
                for b in w["blocks"]
            ),
        )
        h.cli("chat", "--host", "local", "--text", "mock placement selector")
        check(
            "manager placement selector overrides action host",
            any(
                w["title"] == "placement-check" and w["host"] == "local"
                for w in h.snapshot()["workers"]
            ),
        )
        placement_task = next(
            t["task_id"]
            for t in h.snapshot()["tasks"]
            if t["title"] == "placement selector task"
        )
        h.complete_mock_worker(placement_task)
        task_count = len(h.snapshot()["tasks"])
        h.cli("chat", "--text", "mock arbitrary worker command")
        check(
            "manager arbitrary worker command rejected",
            len(h.snapshot()["tasks"]) == task_count,
        )
        h.cli("chat", "--text", "mock arbitrary sidecar command")
        check(
            "manager arbitrary sidecar command rejected",
            not any(
                b["kind"] == "sidecar" and b["name"] == "must-not-run"
                for w in h.snapshot()["workers"]
                for b in w["blocks"]
            ),
        )
        check("handoff CLI", "pick session" in h.cli("handoff", "--worker", repo_worker))
        h.cli("chat", "--text", "mock handoff")
        check("manager handoff", "Handoff:" in h.cli("chat-log"))
        h.run(
            [
                str(ROOT / "scripts" / "fake-rex.sh"),
                "new",
                "manual-full",
                "--keep-open",
                "--json",
                "--",
                "sh",
                "-c",
                "exec sh",
            ]
        )
        h.run(
            [
                str(ROOT / "scripts" / "fake-rex.sh"),
                "run",
                "-s",
                "manual-full",
                "--label",
                "claude",
                "--keep-open",
                "--focus=false",
                "--json",
                "--",
                "sh",
                "-c",
                "sleep 30",
            ]
        )
        check("Rex sessions list", "manual-full" in h.cli("rex-sessions"))
        h.cli("chat", "--text", "mock adopt")
        check(
            "manager adopt",
            any(w["title"] == "manual-full" for w in h.snapshot()["workers"]),
        )

        # Scheduler controls and task operations while dispatch is paused.
        h.cli("pause")
        check("CLI pause", h.snapshot()["paused"] is True)
        queued = h.cli(
            "enqueue",
            "--title",
            "queued mock task",
            "--brief",
            "wait",
            "--worker-name",
            "queued-worker",
        )
        h.cli("priority", "--task", queued, "--priority", "5")
        check("CLI priority", h.task(queued)["priority"] == 5)
        h.cli("hold", "--task", queued)
        check("CLI hold", h.task(queued)["status"] == "held")
        h.cli("resume", "--task", queued)
        check("CLI resume task", h.task(queued)["status"] == "queued")
        h.cli("cancel", "--task", queued)
        check("CLI cancel queued", h.task(queued)["status"] == "cancelled")
        h.cli("retry", "--task", queued)
        check("CLI retry", h.task(queued)["status"] == "queued")
        h.cli("resume-scheduler")
        check("CLI resume scheduler", h.snapshot()["paused"] is False)
        h.complete_mock_worker(queued)

        # Manager task/scheduler/limit/pause/reset actions.
        h.cli("chat", "--text", "mock pause")
        check("manager pause", h.snapshot()["paused"] is True)
        manager_task = h.cli(
            "enqueue",
            "--title",
            "manager ops task",
            "--brief",
            "wait",
            "--worker-name",
            "manager-ops",
        )
        h.cli("chat", "--text", "mock task priority")
        check("manager changes queue priority", h.task(manager_task)["priority"] == 7)
        h.cli("chat", "--text", "mock task hold")
        check("manager task hold", h.task(manager_task)["status"] == "held")
        h.cli("chat", "--text", "mock task resume")
        check("manager task resume", h.task(manager_task)["status"] == "queued")
        h.cli("chat", "--text", "mock task cancel")
        check("manager task cancel", h.task(manager_task)["status"] == "cancelled")
        h.cli("chat", "--text", "mock task archive")
        check("manager archives result", any(t["task_id"] == manager_task for t in h.snapshot()["archived_tasks"]))
        h.cli("chat", "--text", "mock task restore")
        check("manager restores without retry", h.task(manager_task)["status"] == "cancelled")
        h.cli("chat", "--text", "mock task retry")
        check("manager task retry", h.task(manager_task)["status"] == "queued")
        h.cli("chat", "--text", "mock limit")
        check("manager limit", h.snapshot()["worker_limit"] == 3)
        h.cli("limit", "--n", "auto")
        snap = h.snapshot()
        check(
            "CLI limit auto",
            snap["worker_limit_is_auto"] is True
            and snap["worker_limit"] == snap["worker_limit_auto_basis"]["limit"],
            snap["worker_limit_auto_basis"],
        )
        h.cli("limit", "--n", "2")
        snap = h.snapshot()
        check("CLI limit", snap["worker_limit"] == 2 and snap["worker_limit_is_auto"] is False)
        h.cli("chat", "--text", "mock resume scheduler")
        check("manager resume scheduler", h.snapshot()["paused"] is False)
        h.complete_mock_worker(manager_task)

        schedule_id = h.cli(
            "schedule",
            "--title",
            "cli scheduled",
            "--brief",
            "later",
            "--every-secs",
            "3600",
        )
        check("CLI schedule create", schedule_id.startswith("sched_"), schedule_id)
        check("CLI schedules list", "cli scheduled" in h.cli("schedules"))
        h.cli("schedule-disable", "--schedule", schedule_id)
        check("CLI schedule disable", "off" in h.cli("schedules"))
        h.cli("schedule-enable", "--schedule", schedule_id)
        check("CLI schedule enable", "on" in h.cli("schedules"))
        h.cli("schedule-delete", "--schedule", schedule_id)
        check("CLI schedule delete", "cli scheduled" not in h.cli("schedules"))

        h.cli("chat", "--text", "mock schedule")
        check("manager schedule create", len(h.snapshot()["schedules"]) == 1)
        h.cli("chat", "--text", "mock schedule disable")
        check("manager schedule disable", h.snapshot()["schedules"][0]["enabled"] is False)
        h.cli("chat", "--text", "mock schedule enable")
        check("manager schedule enable", h.snapshot()["schedules"][0]["enabled"] is True)
        h.cli("chat", "--text", "mock schedule delete")
        check("manager schedule delete", len(h.snapshot()["schedules"]) == 0)
        h.cli("chat", "--text", "mock reset")
        check("manager reset", "mock reset done" in h.cli("chat-log"))
        h.cli("chat", "--text", "hello manager")
        check("manager reply", "mock manager reply" in h.cli("chat-log"))

        # Archive behavior: keep only the newest finished tasks.
        archived = h.ipc("archive_finished", {"keep": 1})
        check("archive finished", archived["archived"] >= 1, archived)
        check("archived tasks listed", len(h.snapshot()["archived_tasks"]) >= 1)

        # Naming migration for a pre-v0.16 worker whose title is a task title.
        h.stop_daemon()
        db = sqlite3.connect(h.state / "ryugu.db")
        db.execute(
            "UPDATE workers SET title=(SELECT title FROM tasks WHERE worker_id=workers.id LIMIT 1) WHERE id=?",
            (first["worker_id"],),
        )
        db.execute("DELETE FROM settings WHERE key='worker_naming_v1'")
        db.commit()
        db.close()
        h.start_daemon()
        migrated = next(
            w for w in h.snapshot()["workers"] if w["worker_id"] == first["worker_id"]
        )
        check(
            "worker naming migration",
            migrated["title"] == "haskell-fibonacci",
            migrated,
        )

        print(f"FULL VERIFICATION OK ({len(checks)} checks, state: {h.state})")
        return 0
    finally:
        h.stop_daemon()


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"FULL VERIFICATION FAILED: {error}", file=sys.stderr)
        raise
