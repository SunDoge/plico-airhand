"""Native installer action for Anvix. All inputs come from the build graph."""

import plistlib
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path


def run(*args):
    subprocess.run(args, check=True)


def linux(root, binary, license_file, out, arch, version, desktop, icon):
    architecture = {"aarch64": "arm64", "x86_64": "amd64"}[arch]
    for src, dest in [
        (binary, "usr/bin/plico-airhand"),
        (desktop, "usr/share/applications/plico-airhand.desktop"),
        (icon, "usr/share/icons/hicolor/128x128/apps/plico-airhand.png"),
        (license_file, "usr/share/doc/plico-airhand/copyright"),
    ]:
        path = root / dest
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(src, path)
        path.chmod(0o755 if src == binary else 0o644)
    # Derive ABI requirements from the linked binary on the target runner.
    (root / "debian").mkdir()
    (root / "debian/control").touch()
    deps = (
        subprocess.check_output(
            ["dpkg-shlibdeps", "-O", "usr/bin/plico-airhand"], cwd=root, text=True
        )
        .strip()
        .removeprefix("shlibs:Depends=")
    )
    shutil.rmtree(root / "debian")
    (root / "DEBIAN").mkdir()
    (root / "DEBIAN/control").write_text(
        f"Package: plico-airhand\nVersion: {version}\nArchitecture: {architecture}\n"
        "Maintainer: SunDoge <SunDoge@users.noreply.github.com>\n"
        f"Depends: {deps}, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, "
        "gstreamer1.0-plugins-bad, gstreamer1.0-libav\n"
        "Recommends: gstreamer1.0-pipewire, fuse3\n"
        "Description: Airhand remote desktop host and controller\n"
    )
    root.chmod(0o755)
    run("dpkg-deb", "--root-owner-group", "-Zxz", "-z3", "--build", root, out)


def macos(root, binary, license_file, out, arch, version, info, icon, entitlements):
    app = root / "Airhand.app"
    contents = app / "Contents"
    (contents / "MacOS").mkdir(parents=True)
    (contents / "Resources").mkdir()
    exe = contents / "MacOS/plico-airhand"
    shutil.copy(binary, exe)
    exe.chmod(0o755)
    shutil.copy(icon, contents / "Resources/icon.icns")
    shutil.copy(license_file, contents / "Resources/Airhand-LICENSE")
    plist = plistlib.loads(info.read_bytes())
    plist.update(
        CFBundleName="Airhand",
        CFBundleExecutable=exe.name,
        CFBundleIdentifier="com.github.sundoge.plico-airhand",
        CFBundlePackageType="APPL",
        CFBundleIconFile="icon.icns",
        CFBundleVersion=version,
        CFBundleShortVersionString=version,
        LSMinimumSystemVersion="13.0",
        LSUIElement=False,
    )
    (contents / "Info.plist").write_bytes(plistlib.dumps(plist))
    run("lipo", exe, "-verify_arch", "arm64" if arch == "aarch64" else arch)
    run("codesign", "--force", "--sign", "-", "--entitlements", entitlements, app)
    run("codesign", "--verify", "--strict", app)
    (root / "Applications").symlink_to("/Applications")
    run(
        "hdiutil",
        "create",
        "-volname",
        "Airhand",
        "-srcfolder",
        root,
        "-format",
        "UDZO",
        "-ov",
        out,
    )
    run("hdiutil", "verify", out)


def windows(root, binary, license_file, out, arch, version, script, icon):
    if arch != "x86_64":
        raise ValueError("The service installer requires Windows x64")
    run(
        "makensis",
        f"/DVERSION={version}",
        f"/DAIRHAND_EXE={binary}",
        f"/DAIRHAND_ICON={icon}",
        f"/DAIRHAND_LICENSE={license_file}",
        f"/DOUTPUT_FILE={out}",
        script,
    )


if __name__ == "__main__":
    manifest, binary, license_file, out = (Path(arg).resolve() for arg in sys.argv[1:5])
    version = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]["version"]
    installer = {".deb": linux, ".dmg": macos, ".exe": windows}[out.suffix]
    with tempfile.TemporaryDirectory() as temp:
        installer(
            Path(temp),
            binary,
            license_file,
            out,
            sys.argv[5],
            version,
            *(Path(arg).resolve() for arg in sys.argv[6:]),
        )
