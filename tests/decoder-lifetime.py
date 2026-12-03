"""With a test display: check decoder ownership through Flatshot's real entry points."""
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import time


def until(check, label):
    end = time.monotonic() + 5
    while not check():
        if time.monotonic() >= end:
            raise AssertionError(label)
        time.sleep(.02)


binary = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    runtime = root / "run"
    runtime.mkdir(mode=0o700)
    jobs = runtime / "flatshot-rs"
    picture = root / "sample.avif"
    subprocess.run(["avifenc", "-j", "2", "assets/flatshot-rs.png", picture], check=True,
                   stdout=subprocess.DEVNULL)
    # Delay only the test decoder, not the real round-trip tests. exec keeps its PID.
    decoder = root / "avifdec"
    decoder.write_text('#!/bin/sh\nprintf "%d\\n" "$$" > "$HELPER_PID"\nexec sleep 15\n')
    decoder.chmod(0o700)
    marker = root / "helper-pid"
    env = {**os.environ, "PATH": f"{root}:{os.environ['PATH']}", "HELPER_PID": str(marker),
           "XDG_RUNTIME_DIR": str(runtime), "XDG_CONFIG_HOME": str(root / "config")}

    def ipc_command(command=b"ping"):
        try:
            with socket.socket(socket.AF_UNIX) as ipc:
                ipc.settimeout(.5)
                ipc.connect(str(jobs / "ipc"))
                ipc.sendall(command + b"\n")
                return ipc.recv(32).startswith(b"ok")
        except OSError:
            return False

    for action in ["quit", "restart", "kill"]:
        args = ["-i", picture] if action == "kill" else ["--tray"]
        app = subprocess.Popen([binary, *args], env=env)
        try:
            if action != "kill":
                until(ipc_command, "tray IPC did not start")
                subprocess.run([binary, "-i", picture], env=env, check=True, timeout=5)
            until(lambda: marker.exists() and marker.stat().st_size, "helper did not start")
            pid = int(marker.read_text())
            fd = os.pidfd_open(pid)
            try:
                died = select.poll()
                died.register(fd, select.POLLIN)
                assert list(jobs.glob("decoder-job-*/input.avif")), "no private snapshot"
                if action == "restart":
                    # Keep a reference so its inode cannot be reused. An exec
                    # preserves the PID but the new tray binds a fresh socket.
                    old = os.open(jobs / "ipc", os.O_PATH)
                    try:
                        assert ipc_command(b"restart")
                        until(lambda: ipc_command() and (jobs / "ipc").stat().st_ino != os.fstat(old).st_ino,
                              "tray did not restart")
                        assert app.poll() is None
                        assert died.poll(0), "decoder survived tray exec"
                        assert not list(jobs.glob("decoder-job-*")), "restart left private files"
                    finally:
                        os.close(old)
                if action == "kill":
                    app.kill()
                else:
                    subprocess.run([binary, "--quit"], env=env, check=True, timeout=5)
                assert app.wait(timeout=5) == (-9 if action == "kill" else 0)
                assert died.poll(1000), "decoder survived the process that owned it"
                if action != "kill":
                    assert not Path(f"/proc/{pid}").exists(), "decoder was not reaped"
                    assert not list(jobs.glob("decoder-job-*")), "quit left private files"
            finally:
                os.close(fd)
        finally:
            if app.poll() is None:
                app.kill()
                app.wait()
            marker.unlink(missing_ok=True)

    # Abrupt death can't run destructors. Launching the next GUI cleans the
    # old private jobs, even when it doesn't convert an image itself.
    fresh = subprocess.Popen([binary, "--tray"], env=env)
    try:
        until(ipc_command, "fresh tray did not start")
        assert not list(jobs.glob("decoder-job-*")), "fresh instance did not reclaim scratch files"
        subprocess.run([binary, "--quit"], env=env, check=True, timeout=5)
        assert fresh.wait(timeout=5) == 0
    finally:
        if fresh.poll() is None:
            fresh.kill()
            fresh.wait()
    print("ok: tray quit and restart reap decoders; abrupt exit stops it and next start cleans private files")
