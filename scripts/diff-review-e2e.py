"""Exercise a real Git diff, including edits made while the review tab is open."""

import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time


def run(root, binaries):
    repo = root / "repo"
    repo.mkdir()
    endpoint = str(root / "test.sock")
    env = dict(HOME=str(root), PATH=os.environ["PATH"], RYUGU_SOCKET=endpoint,
               RYUGU_STATE_DIR=str(root))

    def git(*args):
        subprocess.run(["git", *args], cwd=repo, check=True, env=env)

    git("init", "-q")
    (repo / "export.txt").write_text("original\n")
    git("add", "export.txt")
    git("-c", "user.name=Test", "-c", "user.email=test@example.org",
        "commit", "-qm", "initial")

    def call(method, **params):
        request = dict(protocol_version=1, request_id="test", method=method,
                       params=params, auth=dict(role="operator", token=token))
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(10)
            client.connect(endpoint)
            client.sendall(json.dumps(request).encode() + b"\n")
            with client.makefile() as stream:
                return json.loads(stream.readline())

    worker = ["sh", "-c", 'echo csv > export.txt && exec "$0" report-result --summary exported',
              str(binaries / "ryugu-cli")]
    daemon = subprocess.Popen(
        [binaries / "ryugu-daemon", "--state-dir", root, "--socket", endpoint,
         "--allowed-root", repo, "--worker-cmd-json", json.dumps(worker)], env=env)
    try:
        for _ in range(100):
            if Path(endpoint).exists():
                break
            time.sleep(0.05)
        token = (root / "operator.token").read_text().strip()
        task = call("enqueue", title="export", brief="test", repo_path=str(repo))["result"]
        for _ in range(100):
            snap = call("snapshot", workflow=True)["result"]
            if snap["workflow"]["reviews"] and snap["reserved_slots"] == 0:
                break
            time.sleep(0.1)
        else:
            raise AssertionError("test worker did not finish")

        worker_id = snap["workflow"]["reviews"][0]["worker_id"]

        def load():
            return call("worker_diff", worker_id=worker_id)["result"]

        def check(diff):
            meta = diff["review"]
            return call("check_diff", worker_id=worker_id, task_id=task["task_id"],
                        expected_revision=meta["expected_revision"], space=meta["space"],
                        expected_fingerprint=diff["fingerprint"],
                        expected_attempt_id=diff["attempt_id"])

        first = load()
        assert "+csv" in first["diff"] and not first["review"]["prior"]
        file = Path(first["worktree"]) / "export.txt"
        assert file.resolve().is_relative_to(root)
        file.write_text("json\n")
        assert check(first)["error"]["code"] == "conflict"
        second = load()
        assert not second["review"]["prior"]
        assert check(second)["result"]["ok"]
        assert load()["review"]["matches"]
        file.write_text("tsv\n")
        latest = load()
        assert latest["review"]["prior"] and not latest["review"]["matches"]
        assert call("snapshot", workflow=True)["result"]["workflow"]["unchecked"] == 1
        print("DIFF REVIEW E2E OK")
    finally:
        daemon.terminate()
        daemon.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory), Path(__file__).resolve().parents[1] / "target/release")
