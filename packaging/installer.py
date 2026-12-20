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


def bundle(sdk, dest, mac, license_text, notice):
    """Copy only the selected plugins and the SDK libraries they import."""
    lib = sdk / ("lib" if mac else "bin")
    plugins = sdk / "lib/gstreamer-1.0"
    # Sign each plugin directly in PlugIns. A dotted directory under
    # Frameworks would be interpreted as a nested bundle by codesign.
    target = dest.parent / "PlugIns" if mac else dest / "gstreamer-1.0"
    dest.mkdir(parents=True, exist_ok=True)
    target.mkdir()
    if mac:
        (dest / "gstreamer-1.0").symlink_to("../PlugIns", target_is_directory=True)
    names = [
        "app",
        "coreelements",
        "videoconvertscale",
        "videoparsersbad",
        "libav",
        "dav1d",
    ]
    names += ["applemedia"] if mac else ["d3d11", "d3d12"]
    pending = [plugins / (f"libgst{x}.dylib" if mac else f"gst{x}.dll") for x in names]
    libs = {p.name.lower(): p for p in lib.glob("*.dylib" if mac else "*.dll")}
    # gio is imported directly by the Rust bindings, independently of the plugins.
    pending.append(lib / ("libgio-2.0.0.dylib" if mac else "gio-2.0-0.dll"))
    seen = set()
    while pending:
        path = pending.pop()
        if path in seen:
            continue
        seen.add(path)
        output = (target if path.parent == plugins else dest) / path.name
        shutil.copy(path, output)
        if mac:
            imports = subprocess.check_output(["otool", "-L", path], text=True)
            for line in imports.splitlines():
                # otool prints an absolute filename header for each architecture.
                if line.endswith(":"):
                    continue
                dep = line.strip().split(" (compatibility")[0]
                if dep.startswith("@rpath/") and Path(dep).name != path.name:
                    pending.append(libs[Path(dep).name.lower()])
                if dep.startswith("/Library/"):
                    raise ValueError(f"non-relocatable dependency {dep}")
            run("codesign", "--force", "--sign", "-", output)
        else:
            import pefile

            with pefile.PE(str(path), fast_load=True) as pe:
                pe.parse_data_directories(
                    directories=[pefile.DIRECTORY_ENTRY["IMAGE_DIRECTORY_ENTRY_IMPORT"]]
                )
                for entry in pe.DIRECTORY_ENTRY_IMPORT:
                    dep = entry.dll.decode().lower()
                    if dep in libs:
                        pending.append(libs[dep])
    # macOS treats everything below Frameworks as signed code.
    licenses = (dest.parent / "Resources" if mac else dest) / "gst-licenses"
    shutil.copytree(sdk / "share/licenses", licenses)
    shutil.copy(license_text, licenses / "LGPL-2.1")
    shutil.copy(notice, licenses / "README.md")


def sdk_root():
    import os

    root = Path(os.environ["GSTREAMER_ROOT"])
    if "1.26.10" not in (root / "lib/pkgconfig/gstreamer-1.0.pc").read_text():
        raise ValueError("Expected the Anvix GStreamer 1.26.10 SDK")
    return root


def portable(
    root,
    binary,
    license_file,
    out,
    arch,
    version,
    readme,
    icons,
    runtime,
    devel,
    lgpl,
    notice,
):
    import zipfile

    bundle(sdk_root(), root, False, lgpl, notice)
    shutil.copy(binary, root / "PlicoAirhand.exe")
    shutil.copy(license_file, root / "Airhand-LICENSE")
    shutil.copy(readme, root / "README.md")
    shutil.copy(icons, root / "airhand-icons.LICENSE")
    if sys.platform == "win32":
        run(root / "PlicoAirhand.exe", "--check-video")
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for file in sorted(root.rglob("*")):
            if file.is_file():
                archive.write(file, Path("plico-airhand") / file.relative_to(root))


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


def macos(
    root,
    binary,
    license_file,
    out,
    arch,
    version,
    info,
    icon,
    entitlements,
    runtime,
    devel,
    lgpl,
    notice,
):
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
    bundle(sdk_root(), contents / "Frameworks", True, lgpl, notice)
    run("codesign", "--force", "--sign", "-", "--entitlements", entitlements, app)
    run("codesign", "--verify", "--strict", app)
    run(exe, "--check-video")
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


def windows(
    root,
    binary,
    license_file,
    out,
    arch,
    version,
    script,
    icon,
    runtime,
    devel,
    lgpl,
    notice,
):
    if arch != "x86_64":
        raise ValueError("The service installer requires Windows x64")
    bundle(sdk_root(), root, False, lgpl, notice)
    # Remove only files shipped by this installer on uninstall.
    cleanup = root / "cleanup.nsh"
    cleanup.write_text(
        "".join(f'Delete "$INSTDIR\\{p.name}"\n' for p in root.glob("*.dll"))
    )
    run(
        "makensis",
        f"/DGST_DIR={root}",
        f"/DGST_CLEANUP={cleanup}",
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
    installer = {".deb": linux, ".dmg": macos, ".exe": windows, ".zip": portable}[
        out.suffix
    ]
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
