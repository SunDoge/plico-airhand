"""Anvix action for native Linux Type 2 AppImages."""

import platform
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def copy(src, dest, mode=0o644):
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dest)
    dest.chmod(mode)


def build(
    out,
    arch,
    binary,
    runtime,
    launcher,
    desktop,
    icon,
    license_file,
    icons,
    app_license,
    lgpl,
):
    if arch != platform.machine():
        raise ValueError(
            "AppImage requires a native Linux runner for the target architecture"
        )
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "AppDir"
        notices = root / "usr/share/doc/plico-airhand"
        copy(binary, root / "usr/bin/plico-airhand", 0o755)
        copy(launcher, root / "AppRun", 0o755)
        copy(desktop, root / "plico-airhand.desktop")
        copy(icon, root / "plico-airhand.png")
        (root / ".DirIcon").symlink_to("plico-airhand.png")
        copy(license_file, notices / "Airhand-LICENSE")
        copy(icons, notices / "airhand-icons.LICENSE")
        copy(app_license, notices / "AppImage-LICENSE")
        copy(lgpl, notices / "LGPL-2.1")

        image = Path(tmp) / "filesystem.squashfs"
        subprocess.run(
            [
                "mksquashfs",
                root,
                image,
                "-noappend",
                "-all-root",
                "-no-progress",
                "-comp",
                "zstd",
            ],
            check=True,
        )
        with out.open("wb") as dest:
            for part in (runtime, image):
                with part.open("rb") as src:
                    shutil.copyfileobj(src, dest)
        out.chmod(0o755)


if __name__ == "__main__":
    build(Path(sys.argv[1]), sys.argv[2], *map(Path, sys.argv[3:]))
