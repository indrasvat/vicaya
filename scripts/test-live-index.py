#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = []
# ///
"""Compare the daemon's live index with a fresh fixture walk on macOS."""

import fcntl
import json
import os
import random
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from collections.abc import Callable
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
        for path in [folder, *(folder / name for name in [*dirs, *files])]:
            if not path.is_symlink() and path not in ignored:
                stat = path.stat()
                entries[str(path)] = (0, 0) if path.is_dir() else (stat.st_size, int(stat.st_mtime))
    return entries


def init_fixture(
    binaries: Path, root: Path, state: Path, index_path: Path | None = None
) -> dict[str, str]:
    env = dict(os.environ, VICAYA_DIR=str(state), VICAYA_NO_UPDATE_CHECK="1")
    subprocess.run([binaries / "vicaya", "init"], env=env, check=True, stdout=subprocess.PIPE)
    (state / "config.toml").write_text(
        f"index_roots = [{json.dumps(str(root))}]\n"
        f"index_path = {json.dumps(str(index_path or state / 'index'))}\n"
        "exclusions = []\nmax_memory_mb = 128\n"
        "[performance]\nscanner_threads = 2\nreconcile_hour = 3\n"
    )
    return env


def wait_ready(state: Path, daemon: subprocess.Popen) -> None:
    deadline = time.monotonic() + 5
    while True:
        try:
            status = request(state, "status")
            assert status["pid"] == daemon.pid
            if not status.get("initializing", False):
                return
        except OSError:
            pass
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

    def recover(label: str, damaged: bytes) -> bool:
        index.write_bytes(damaged)
        result = subprocess.run(
            [binaries / "vicaya", "search", "needle", "--format", "plain"],
            env=env, capture_output=True, text=True, timeout=7,
        )
        repaired = (
            result.returncode == 0
            and "Index was damaged" in result.stderr
            and str(root / "needle") in result.stdout
        )
        if repaired:
            print(f"PASS {label} snapshot rebuilt with a startup message")
        else:
            failures.append(f"{label} snapshot startup exit={result.returncode}: {result.stderr.strip()}")
        if (state / "daemon.sock").exists():
            subprocess.run([binaries / "vicaya", "daemon", "stop"], env=env, check=True, timeout=5)
        return repaired

    abandoned = index.parent / ".vicaya-snapshot-abandoned"
    abandoned.write_bytes(b"an interrupted writer")
    if recover("short", b"short"):
        assert not abandoned.exists()
        valid = index.read_bytes()
        recover("corrupted", valid[:-1] + bytes([valid[-1] ^ 1]))
        recover("unsupported version", valid[:8] + (99).to_bytes(4, "little") + valid[12:])
        # v1.5.1 stored the same bincode tuple without a snapshot header.
        recover("legacy headerless", valid[16:])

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

    # Delay the socket while ownership remains held, as during snapshot loading.
    with (state / "daemon.lock").open("a") as lock, socket.socket(socket.AF_UNIX) as listener:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        search = subprocess.Popen(
            [binaries / "vicaya", "search", "needle", "--format", "plain"],
            env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            search.wait(timeout=0.3)
        except subprocess.TimeoutExpired:
            address = state / "daemon.sock"
            listener.bind(str(address))
            listener.listen()
            listener.settimeout(3)
            status = dict(type="status", pid=os.getpid(), indexed_files=1,
                          trigram_count=1, arena_size=1, last_updated=0)
            result = dict(type="searchresults", results=[
                dict(path=str(root / "needle"), name="needle", score=1, size=0, mtime=0),
            ])
            try:
                for kind, response in [("status", status), ("search", result)]:
                    client, _ = listener.accept()
                    with client, client.makefile("rb") as stream:
                        client.settimeout(3)
                        assert json.loads(stream.readline())["type"] == kind
                        client.sendall(json.dumps(response).encode() + b"\n")
                stdout, stderr = search.communicate(timeout=5)
                if search.returncode != 0 or str(root / "needle") not in stdout:
                    failures.append(f"search while daemon was starting: {stderr.strip()}")
                else:
                    print("PASS search waits for the starting owner's socket")
            finally:
                address.unlink()
        else:
            _, stderr = search.communicate()
            failures.append(f"search returned before the owner's socket was ready: {stderr.strip()}")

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
    alternate = fixture / "other"
    other_env = init_fixture(binaries, root, alternate, index.parent)
    previous_failures = len(failures)
    with (fixture / "shared-index.log").open("w") as log:
        owner = subprocess.Popen([command], env=env, stdout=log, stderr=log)
        try:
            wait_ready(state, owner)
            active_temp = index.parent / ".vicaya-snapshot-active"
            active_temp.write_bytes(b"active writer")
            other = subprocess.Popen(
                [command], env=other_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            try:
                _, stderr = other.communicate(timeout=1)
            except subprocess.TimeoutExpired:
                wait_ready(alternate, other)
                stop(alternate, other)
                failures.append("a second daemon started on the shared snapshot directory")
            else:
                if other.returncode == 0 or "already owned" not in stderr:
                    failures.append(f"second owner exited without a lock error: {stderr.strip()}")
            if not active_temp.exists():
                failures.append("the second daemon removed a shared snapshot temp")
                active_temp.write_bytes(b"active writer")
            offline = subprocess.run(
                [binaries / "vicaya", "rebuild"], env=other_env,
                capture_output=True, text=True, timeout=5,
            )
            if offline.returncode == 0 or "already owned" not in offline.stderr:
                failures.append("offline rebuild was not blocked by the snapshot owner")
            if not active_temp.exists():
                failures.append("offline rebuild removed a shared snapshot temp")
            if len(failures) == previous_failures:
                print("PASS shared snapshot directory rejects other daemon and offline writers")
        finally:
            stop(state, owner)
    if failures:
        raise AssertionError("\n".join(failures))


def seeded_mutations(root: Path, outside: Path, compare: Callable[[str], None]) -> None:
    seed = 0x55CAFE
    rng = random.Random(seed)
    print(f"Filesystem fixture seed {seed:#x}", flush=True)
    inside = root / "seeded"
    away = outside / "seeded"
    inside.mkdir()
    away.mkdir()
    for number in range(4):
        folder = inside / f"folder-{number}"
        folder.mkdir()
        (folder / "file").write_text(f"initial-{number}")
    compare("seeded initial folders")

    operations = ["move-folder", "move-file", "link", "edit", "delete", "replace"] * 4
    rng.shuffle(operations)
    for step, operation in enumerate(operations):
        folders = sorted([*inside.iterdir(), *away.iterdir()])
        files = sorted(path for folder in folders for path in folder.iterdir())
        if not files:
            (rng.choice(folders) / "file").write_text("new seed file")
            files = sorted(path for folder in folders for path in folder.iterdir())
        path = rng.choice(files)
        if operation == "move-folder":
            folder = rng.choice(folders)
            destination = away if folder.parent == inside else inside
            folder.rename(destination / folder.name)
        elif operation == "move-file":
            path.rename(rng.choice(folders) / f"move-{step}")
        elif operation == "link":
            (rng.choice(folders) / f"alias-{step}").hardlink_to(path)
        elif operation == "edit":
            with path.open("a") as writer:
                writer.write(f" edit-{step}")
        elif operation == "delete":
            path.unlink()
        else:
            path.unlink()
            path.write_text(f"replacement inode {step}")
        compare(f"seeded {step:02d} {operation}")


def exercise(binaries: Path, fixture: Path) -> None:
    root, state, outside = (fixture / name for name in ("root", "state", "outside"))
    project = root / "project"
    project.mkdir(parents=True)
    outside.mkdir()
    original = project / "engine.rs"
    original.write_text("initial")
    private = root / "private"
    private.mkdir()
    (private / "under-private").write_text("requires directory permissions")
    private.chmod(0)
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
            now = time.monotonic()
            if actual == expected and now <= deadline:
                print(f"PASS {label}", flush=True)
                return
            if now >= deadline:
                missing = expected.keys() - actual.keys()
                stale = actual.keys() - expected.keys()
                changed = {p for p in expected.keys() & actual.keys() if expected[p] != actual[p]}
                failure = f"{label}: exceeded 2s; missing={sorted(missing)} stale={sorted(stale)} metadata={sorted(changed)}"
                failures.append(failure)
                print(f"FAIL {failure}", flush=True)
                return
            time.sleep(0.02)

    with (fixture / "daemon.log").open("w") as log:
        daemon = subprocess.Popen([binaries / "vicaya-daemon"], env=env, stdout=log, stderr=log)
        try:
            wait_ready(state, daemon)

            compare("initial snapshot")
            private.chmod(0o700)
            compare("permission change makes the subtree searchable")
            private.chmod(0)
            compare("permission change removes inaccessible descendants")
            private.chmod(0o700)
            compare("restored permissions make descendants searchable again")
            hardlink = project / "hard.rs"
            hardlink.hardlink_to(original)
            compare("hard link preserves original")
            hardlink.write_text("edited through hard link")
            compare("hard links share fresh metadata")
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
            assert sorted(p.name for p in (state / "index").iterdir()) == [
                ".vicaya-index.lock", "index.bin",
            ]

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
            seeded_mutations(root, outside, compare)
        finally:
            if private.exists():
                private.chmod(0o700)
            stop(state, daemon)
    if failures:
        raise AssertionError("\n".join(failures))


def burst(binaries: Path, fixture: Path) -> None:
    root, state = fixture / "root", fixture / "state"
    root.mkdir()
    (root / "needle").touch()
    env = init_fixture(binaries, root, state)

    def create_files() -> float:
        for number in range(2000):
            (root / f"burst-{number:04d}.txt").touch()
        return time.monotonic()

    with (fixture / "daemon.log").open("w") as log:
        daemon = subprocess.Popen([binaries / "vicaya-daemon"], env=env, stdout=log, stderr=log)
        try:
            wait_ready(state, daemon)
            with ThreadPoolExecutor() as pool:
                pending = pool.submit(create_files)
                slowest = 0.0
                while True:
                    start = time.monotonic()
                    needle = request(state, "search", query="needle", limit=1)
                    elapsed = time.monotonic() - start
                    assert len(needle["results"]) == 1
                    slowest = max(slowest, elapsed)
                    rows = request(state, "search", query="burst", limit=2000)["results"]
                    if pending.done():
                        since_last_write = time.monotonic() - pending.result()
                        if len(rows) == 2000 or since_last_write >= 1:
                            break
                    time.sleep(0.02)
            assert slowest < 0.25, f"search stalled for {slowest:.3f}s"
            assert len(rows) == 2000 and since_last_write < 1, f"{len(rows)} results after {since_last_write:.3f}s"
            print(f"PASS 2000 files searchable after {since_last_write:.3f}s, slowest concurrent needle search {slowest:.3f}s")
        finally:
            stop(state, daemon)


def main() -> None:
    if sys.platform != "darwin":
        raise SystemExit("This test requires macOS FSEvents")
    with tempfile.TemporaryDirectory(prefix="vc55-", dir="/tmp") as fixture:
        scenarios = {"--lifecycle": lifecycle, "--burst": burst}
        scenario = scenarios[sys.argv[2]] if len(sys.argv) > 2 else exercise
        scenario(Path(sys.argv[1]).resolve(), Path(fixture).resolve())


if __name__ == "__main__":
    main()
