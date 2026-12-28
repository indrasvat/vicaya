#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = []
# ///
"""Compare the daemon's live index with a fresh fixture walk on macOS."""

import fcntl
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def request(directory: Path, kind: str, **fields: object) -> dict:
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(2)
        client.connect(str(directory / "daemon.sock"))
        client.sendall(json.dumps(dict(type=kind, **fields)).encode() + b"\n")
        with client.makefile("rb") as reply:
            return json.loads(reply.readline())


def fresh_walk(root: Path) -> dict[str, tuple[int, int]]:
    entries = {}
    if not root.exists():
        return entries
    ignored = set()
    for folder, dirs, files in root.walk():
        rules = folder / ".ignore"
        if rules.exists():
            ignored.update(folder / name for name in rules.read_text().splitlines())
        dirs[:] = [name for name in dirs if folder / name not in ignored]
        for path in [folder, *(folder / name for name in files)]:
            if not path.is_symlink() and path not in ignored:
                stat = path.stat()
                entries[str(path)] = (0, 0) if path.is_dir() else (stat.st_size, int(stat.st_mtime))
    return entries


def init_fixture(binaries: Path, root: Path, state: Path) -> dict[str, str]:
    env = dict(os.environ, VICAYA_DIR=str(state), VICAYA_NO_UPDATE_CHECK="1")
    subprocess.run([binaries / "vicaya", "init"], env=env, check=True, stdout=subprocess.PIPE)
    (state / "config.toml").write_text(
        f"index_roots = [{json.dumps(str(root))}]\n"
        f"index_path = {json.dumps(str(state / 'index'))}\n"
        "exclusions = []\nmax_memory_mb = 128\n"
        "[performance]\nscanner_threads = 2\nreconcile_hour = 3\n"
    )
    return env


def wait_ready(state: Path, daemon: subprocess.Popen) -> None:
    deadline = time.monotonic() + 5
    while True:
        try:
            assert request(state, "status")["pid"] == daemon.pid
            return
        except OSError:
            if daemon.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("Daemon did not become ready")
            time.sleep(0.02)


def stop(state: Path, daemon: subprocess.Popen) -> None:
    if daemon.poll() is None:
        assert request(state, "status")["pid"] == daemon.pid
        assert request(state, "shutdown")["type"] == "ok"
        daemon.wait(timeout=5)


def lifecycle(binaries: Path, fixture: Path) -> None:
    root, state = fixture / "root", fixture / "state"
    root.mkdir()
    (root / "needle").touch()
    env = init_fixture(binaries, root, state)
    command = binaries / "vicaya-daemon"
    index = state / "index" / "index.bin"
    failures = []

    def launch_probe(argument: str, expected_code: int, expected_text: str) -> None:
        with (fixture / "probe.log").open("w") as log:
            probe = subprocess.Popen([command, argument], env=env, stdout=log, stderr=log)
            try:
                probe.wait(timeout=1)
            except subprocess.TimeoutExpired:
                stop(state, probe)
                failures.append(f"{argument} started a daemon")
                return
        output = (fixture / "probe.log").read_text()
        if probe.returncode != expected_code or expected_text not in output or index.exists():
            failures.append(f"{argument} exit={probe.returncode}, output={output!r}")
        else:
            print(f"PASS daemon {argument}")

    for args in [("--help", 0, "Usage:"), ("--version", 0, "vicaya-daemon"), ("--unknown", 2, "unexpected")]:
        index.unlink(missing_ok=True)
        launch_probe(*args)

    index.write_bytes(b"short")
    # Let the CLI start the daemon against the corrupt snapshot in the private state directory.
    result = subprocess.run(
        [binaries / "vicaya", "search", "needle", "--format", "plain"],
        env=env, capture_output=True, text=True, timeout=7,
    )
    if result.returncode or "Index was damaged" not in result.stderr or str(root / "needle") not in result.stdout:
        failures.append(f"short snapshot startup exit={result.returncode}: {result.stderr.strip()}")
    else:
        print("PASS short snapshot rebuilt with a startup message")
        subprocess.run([binaries / "vicaya", "daemon", "stop"], env=env, check=True, timeout=5)

    index.unlink(missing_ok=True)
    with (state / "daemon.lock").open("a") as lock, (fixture / "locked.log").open("w") as log:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        contender = subprocess.Popen([command], env=env, stdout=log, stderr=log)
        try:
            contender.wait(timeout=1)
        except subprocess.TimeoutExpired:
            stop(state, contender)
        if index.exists() or not contender.returncode:
            failures.append("daemon touched the index before claiming ownership")
        else:
            print("PASS daemon claims ownership before writing snapshot")

    with (fixture / "owners.log").open("w") as log:
        contenders = [
            subprocess.Popen([command], env=env, stdout=log, stderr=log)
            for _ in range(2)
        ]
        try:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                running = [child for child in contenders if child.poll() is None]
                if len(running) == 1:
                    wait_ready(state, running[0])
                    assert index.stat().st_size > 16
                    print("PASS concurrent starts leave one searchable owner")
                    break
                time.sleep(0.02)
            else:
                failures.append("concurrent starts did not leave exactly one owner")
        finally:
            for child in contenders:
                if child.poll() is None and request(state, "status")["pid"] == child.pid:
                    stop(state, child)
    if failures:
        raise AssertionError("\n".join(failures))


def exercise(binaries: Path, fixture: Path) -> None:
    root, state, outside = (fixture / name for name in ("root", "state", "outside"))
    project = root / "project"
    project.mkdir(parents=True)
    outside.mkdir()
    original = project / "engine.rs"
    original.write_text("initial")
    env = init_fixture(binaries, root, state)
    failures = []

    def compare(label: str) -> None:
        expected = fresh_walk(root)
        deadline = time.monotonic() + 2
        while True:
            response = request(state, "search", query="", recent_if_empty=True, limit=10000)
            actual = {
                row["path"]: (0, 0) if Path(row["path"]).is_dir() else (row["size"], row["mtime"])
                for row in response["results"]
            }
            if actual == expected:
                print(f"PASS {label}", flush=True)
                return
            if time.monotonic() >= deadline:
                missing = expected.keys() - actual.keys()
                stale = actual.keys() - expected.keys()
                changed = {p for p in expected.keys() & actual.keys() if expected[p] != actual[p]}
                failure = f"{label}: missing={sorted(missing)} stale={sorted(stale)} metadata={sorted(changed)}"
                failures.append(failure)
                print(f"FAIL {failure}", flush=True)
                return
            time.sleep(0.02)

    with (fixture / "daemon.log").open("w") as log:
        daemon = subprocess.Popen([binaries / "vicaya-daemon"], env=env, stdout=log, stderr=log)
        try:
            wait_ready(state, daemon)

            compare("initial snapshot")
            hardlink = project / "hard.rs"
            hardlink.hardlink_to(original)
            compare("hard link preserves original")
            (project / "sym.rs").symlink_to(original)
            (project / "loop").symlink_to(root, target_is_directory=True)
            compare("symlinks preserve original and avoid loops")
            renamed = root / "renamed"
            with original.open("a") as writer:
                project.rename(renamed)
                writer.write(" edited after rename")
            compare("rename folder during write")
            uppercase = root / "RENAMED"
            renamed.rename(uppercase)
            compare("case-only rename")
            incoming = outside / "incoming"
            incoming.mkdir()
            (incoming / "new.txt").write_text("new")
            moved_in = root / incoming.name
            incoming.rename(moved_in)
            compare("folder moved in")
            moved_in.rename(incoming)
            compare("folder moved out")
            (uppercase / "hard.rs").rename(outside / "moved.rs")
            compare("file moved out")
            (uppercase / "engine.rs").unlink()
            compare("delete")

            with ThreadPoolExecutor() as pool:
                rebuild = pool.submit(request, state, "rebuild", dry_run=False)
                (uppercase / "hidden.txt").write_text("ignored")
                (uppercase / ".ignore").write_text("hidden.txt\n")
                (uppercase / "visible.txt").write_text("created during rebuild")
                assert rebuild.result()["type"] == "rebuildcomplete"
            compare("ignore rules and edits during rebuild")
            root.rename(outside / "moved-root")
            compare("configured root moved away")
            root.mkdir()
            (root / "restored.txt").write_text("new root")
            compare("recreated root reconciles")
            (root / "restored.txt").write_text("new root stays watched")
            compare("recreated root stays watched")
        finally:
            stop(state, daemon)
    if failures:
        raise AssertionError("\n".join(failures))


def main() -> None:
    if sys.platform != "darwin":
        raise SystemExit("This test requires macOS FSEvents")
    with tempfile.TemporaryDirectory(prefix="vc55-", dir="/tmp") as fixture:
        scenario = lifecycle if "--lifecycle" in sys.argv[2:] else exercise
        scenario(Path(sys.argv[1]).resolve(), Path(fixture).resolve())


if __name__ == "__main__":
    main()
