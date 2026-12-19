"""Connect a docker exec client to the container's private graphical session."""
import hashlib
import json
import os
import sys
import time

path = "/tmp/desktop.json"
args = sys.argv[1:]
if args[:1] == ["--ready"]:
    # The app may be launched before the compositor is ready. Wait until
    # the same desktop bus used by the harness can see its window.
    import runpy
    reader = runpy.run_path("linux/accessibility.py")["Accessibility"](headless=True)
    deadline = time.monotonic() + 6
    while not any(w["app"] == "gnome-text-editor" for w in reader.windows()):
        if time.monotonic() >= deadline:
            sys.exit("The editor did not open in the container")
        time.sleep(.05)
    env = {k: os.environ[k] for k in ("DBUS_SESSION_BUS_ADDRESS", "DISPLAY", "XAUTHORITY",
                                     "WAYLAND_DISPLAY", "GDK_BACKEND", "XDG_SESSION_TYPE",
                                     "XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP", "SWAYSOCK",
                                     "DBUS_SYSTEM_BUS_ADDRESS")
           if k in os.environ}
    with open(path + ".new", "w") as f:
        json.dump([args[1], env], f)
    os.replace(path + ".new", path)
    sys.exit(0)

with open(path) as f:
    backend, env = json.load(f)
os.environ.update(env)
# The hand's --dir is an opaque session ID, never a mount or a path to open.
if args[:1] == ["--dir"] and len(args) > 1:
    args[1] = "/tmp/session-" + hashlib.sha256(os.fsencode(args[1])).hexdigest()[:32]
else:
    args[:0] = ["--dir", "/tmp/session"]
idx = 3 if args[2:3] == ["--json"] else 2
if args[idx:idx+1] == ["--policy"]:
    policy = json.loads(args[idx+1])
    if policy.get("backend", backend) != backend:
        sys.exit("backend differs from container")
    policy["backend"] = backend
    args[idx+1] = json.dumps(policy)
else:
    args[idx:idx] = ["--policy", json.dumps({"backend": backend})]
os.execv("./desktop-harness", ["desktop-harness", *args])
