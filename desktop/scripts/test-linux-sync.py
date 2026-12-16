#!/usr/bin/env python3
"""Two real agents, two independent X11 or Wayland clipboards, real mDNS and encrypted sync."""
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

args = sys.argv[1:]
use_wayland = "--wayland" in args
if use_wayland:
    args.remove("--wayland")
binary = str(Path(args[0] if args else "target/debug/carryover").resolve())
processes = []

def wait(check, message):
    for _ in range(150):
        try:
            if check():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.1)
    raise AssertionError(message)

with tempfile.TemporaryDirectory(prefix="carryover-real-sync-") as temporary:
    root = Path(temporary)
    environments = []
    try:
        for index in range(2):
            if use_wayland:
                runtime = root / f"runtime-{index}"
                runtime.mkdir(mode=0o700)
                config = root / f"sway-{index}.conf"
                config.write_text("output * mode 1280x720\n")
                env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime), WLR_BACKENDS="headless",
                           WLR_LIBINPUT_NO_DEVICES="1", WLR_RENDERER="pixman")
                env.pop("DISPLAY", None)
                env.pop("WAYLAND_DISPLAY", None)
                with (root / f"sway-{index}.log").open("w") as sway_log:
                    compositor = subprocess.Popen(["sway", "--unsupported-gpu", "-c", str(config)],
                                                  env=env, stdout=sway_log, stderr=sway_log)
                processes.append(compositor)
                for _ in range(100):
                    sockets = [p for p in runtime.glob("wayland-*") if not p.name.endswith(".lock")]
                    if sockets:
                        break
                    if compositor.poll() is not None:
                        raise AssertionError((root / f"sway-{index}.log").read_text())
                    time.sleep(0.1)
                else:
                    raise AssertionError("Wayland socket did not appear")
                env["WAYLAND_DISPLAY"] = sockets[0].name
                environments.append(env)
            else:
                read_fd, write_fd = os.pipe()
                processes.append(subprocess.Popen(["Xvfb", "-displayfd", str(write_fd), "-screen", "0", "1024x768x24"],
                                 pass_fds=(write_fd,), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
                os.close(write_fd)
                with os.fdopen(read_fd) as pipe:
                    display = pipe.readline().strip()
                assert display
                env = dict(os.environ, DISPLAY=":" + display)
                env.pop("WAYLAND_DISPLAY", None)
                environments.append(env)
        def command(index, *cmd_args, **kwargs):
            return subprocess.run([binary, "--config-dir", str(root / str(index)), *cmd_args],
                                  env=environments[index], stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, check=True, **kwargs).stdout
        command(0, "init")
        code = command(0, "pairing-code")
        command(1, "join", input=code)
        for i in range(2):
            command(i, "clip", f"local clipboard {i}")
            with (root / f"{i}.log").open("w") as log:
                processes.append(subprocess.Popen([binary, "--config-dir", str(root / str(i)), "run", "--port", "0", "--name", f"Linux {i}"],
                                 env=environments[i], stdout=log, stderr=log))
        wait(lambda: all("connected to Linux" in (root / f"{i}.log").read_text() for i in range(2)), "mDNS did not connect the two agents")
        assert command(0, "clip").strip() == b"local clipboard 0"
        assert command(1, "clip").strip() == b"local clipboard 1"
        image = Path(__file__).resolve().parents[2] / "assets/icon.png"
        for sender in range(2):
            receiver = 1 - sender
            text = f"real Linux clipboard {sender} — λ\n"
            command(sender, "clip", text)
            wait(lambda: command(receiver, "clip") == (text + "\n").encode(), "text did not sync exactly")
            command(sender, "clip", "--image", str(image))
            destination = root / f"received-{receiver}.png"
            def received_image():
                command(receiver, "clip", "--save-image", str(destination))
                return destination.read_bytes() == image.read_bytes()
            wait(received_image, "PNG did not sync exactly")
        time.sleep(0.7)
        for i in range(2):
            log = (root / f"{i}.log").read_text()
            assert log.count("sending ") == 2, f"a received clipboard was echoed back (agent {i} sent {log.count('sending ')}):\n{log}"
            assert log.count("received ") == 2, f"unexpected received clip count (agent {i} received {log.count('received ')}):\n{log}"
        backend = "Wayland" if use_wayland else "X11"
        print(f"PASS ({backend}): two real agents discovered via mDNS; startup preserves both clipboards; Unicode/newlines and PNG sync both ways without echoes.")
    finally:
        for process in reversed(processes):
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
