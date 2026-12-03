"""Check forwarding decisions with a private, one-request tray stand-in."""
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile

binary = sys.argv[1]
# Reuse only the real X11 tray's socket *name*, never its socket or directory.
[name] = [p.name for p in (Path(os.environ["XDG_RUNTIME_DIR"]) / "flatshot-rs").iterdir() if p.is_socket()]
with tempfile.TemporaryDirectory() as runtime:
    env = dict(os.environ, XDG_RUNTIME_DIR=runtime, FLATSHOT_PLATFORM="x11", WAYLAND_DISPLAY="wayland-nested")
    # --quit is a successful no-op without a tray. An unconfirmed request is not.
    assert subprocess.run([binary, "--quit"], env=env, timeout=5).returncode == 0
    private = Path(runtime) / "flatshot-rs"
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(private / name))
        listener.listen()
        listener.settimeout(3)
        for reply, want_code, message in [(b"busy\n", 1, b"busy"), (b"ok", 1, b"did not confirm"), (b"ok\n", 0, b"")]:
            with subprocess.Popen([binary, "--settings"], env=env, stderr=subprocess.PIPE) as cli:
                try:
                    conn, _ = listener.accept()
                    conn.settimeout(3)
                    with conn, conn.makefile("rb") as reader:
                        assert reader.readline().endswith(b" settings\n")
                        conn.sendall(reply)
                    _, stderr = cli.communicate(timeout=3)
                    assert cli.returncode == want_code and message in stderr, (cli.returncode, stderr)
                finally:
                    cli.kill()
