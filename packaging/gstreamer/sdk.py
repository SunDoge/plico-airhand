"""Install the pinned GStreamer SDK on the native release runner."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def prepare():
    windows = sys.platform == "win32"
    if not windows and sys.platform != "darwin":
        raise SystemExit("Use distro packages on Linux")
    cmd = [
        "mise",
        "exec",
        "--",
        "anvix",
        "build",
        "--json",
        ":gst-runtime",
        ":gst-devel",
    ]
    output = subprocess.check_output(cmd, text=True)
    files = {
        a["label"]: a["path"]
        for a in map(json.loads, output.splitlines())
        if a["type"] == "artifact"
    }
    if windows:
        subprocess.check_call(
            [sys.executable, "-m", "pip", "install", "pefile==2024.8.26"]
        )
        dest = Path(tempfile.mkdtemp(prefix="gst-sdk-"))
    for label in ("//:gst-runtime", "//:gst-devel"):
        package = files[label]
        if windows:
            # msiexec rejects the extended-length cache paths returned by Anvix.
            with tempfile.TemporaryDirectory() as staging:
                local = shutil.copyfile(package, Path(staging) / Path(package).name)
                subprocess.check_call(
                    ["msiexec.exe", "/a", str(local), "/qn", f"TARGETDIR={dest}"]
                )
        else:
            subprocess.check_call(
                ["sudo", "installer", "-pkg", package, "-target", "/"]
            )
    if windows:
        root = next(dest.rglob("gstreamer-1.0.pc")).parents[2]
    else:
        root = Path("/Library/Frameworks/GStreamer.framework/Versions/1.0")
    env = {"GSTREAMER_ROOT": str(root), "PKG_CONFIG_PATH": str(root / "lib/pkgconfig")}
    if not windows:
        env["PKG_CONFIG_ALLOW_CROSS"] = "1"
    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as f:
        for key, value in env.items():
            print(f"{key}={value}", file=f)
    with open(os.environ["GITHUB_PATH"], "a", encoding="utf-8") as f:
        print(root / "bin", file=f)


if __name__ == "__main__":
    prepare()
