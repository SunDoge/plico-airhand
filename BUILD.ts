import { http } from "anvix/http";
import { workspace as cargoWorkspace } from "anvix/cargo";
import { genRule, type Source } from "anvix/core";
import { host, target as platform } from "anvix/platform";
import { readToml } from "anvix/toml";
import { external } from "anvix/external";

cargoWorkspace({ locked: true, externalSources: ["airhand"] });

const { version } = (readToml("Cargo.toml") as { package: { version: string } }).package;
const windows = platform.os === "windows";
// Native installers need the Cargo version, service hooks or Apple privacy keys.
const source = external("airhand");
const client = (path: string) => source.path("client/src-tauri/" + path);
const formats = {
  linux: { ext: "deb", inputs: ["packaging/linux.desktop", client("icons/128x128.png")] },
  windows: { ext: "exe", inputs: ["packaging/windows/Airhand.nsi", "assets/plico-airhand.ico"] },
  macos: { ext: "dmg", inputs: [client("Info.plist"), client("icons/icon.icns"), client("Entitlements.plist")] },
};
const format = formats[platform.os as keyof typeof formats];
const desktop = windows || platform.os === "macos";
const gstInputs: Source[] = [];
if (desktop) {
  const sdk = windows ? "windows/1.26.10/msvc" : "macos/1.26.10";
  const base = `https://gstreamer.freedesktop.org/data/pkg/${sdk}` as const;
  for (const dev of [false, true]) {
    const out = `gstreamer-1.0-${dev ? "devel-" : ""}${windows ? "msvc-x86_64-1.26.10.msi" : "1.26.10-universal.pkg"}`;
    const sha256 = windows
      ? (dev ? "8487a115fea3b0b0b4c55a9a413ad1adab0fe78f6681feedc60858a48613a121" : "a863bf3faa49e9f33bd3cc42967b473482d4dc98655ed95cba1ac59f26fb0cfb")
      : (dev ? "fee92b27b495b74117a215067cb4df8520fefd016acecaba305b548720f0837d" : "48898f1969dc79f8d0523a717215e30d7fd5cb58640a810a824410c684353abc");
    const file = http.file({ name: dev ? "gst-devel" : "gst-runtime", out, urls: [`${base}/${out}`], sha256 });
    gstInputs.push(file);
  }
  gstInputs.push("packaging/gstreamer/LGPL-2.1", "packaging/gstreamer/desktop.md");
}
if (format) {
  for (const name of windows ? ["installer", "portable"] : ["installer"]) {
    const zip = name === "portable";
    const inputs = [...(zip ? ["README.md", "assets/airhand-icons.LICENSE"] : format.inputs), ...gstInputs];
    genRule({
      name, package: true,
      tool: host.os === "windows" ? "python" : "python3",
      srcs: ["packaging/installer.py", "Cargo.toml", source.path("LICENSE"), ...inputs],
      deps: ["//:plico-airhand"],
      out: `plico-airhand-${version}-${platform.os}-${platform.arch}.${zip ? "zip" : format.ext}`,
      args: ["{src:0}", "{src:1}", "{dep:0}", "{src:2}", "{out}", platform.arch,
        ...inputs.map((_, i) => `{src:${i + 3}}`)],
    });
  }
}

if (platform.os === "linux" && (platform.arch === "x86_64" || platform.arch === "aarch64")) {
  const runtime = http.file({
    name: "appimage-runtime",
    out: `runtime-${platform.arch}`,
    urls: [`https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-${platform.arch}`],
    sha256: platform.arch === "x86_64"
      ? "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"
      : "00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444",
  });
  const inputs = [
    runtime, "packaging/AppRun", ...formats.linux.inputs, source.path("LICENSE"),
    "assets/airhand-icons.LICENSE", "packaging/AppImage-LICENSE", "packaging/gstreamer/LGPL-2.1",
  ];
  genRule({
    name: "appimage", package: true, tool: "python3",
    srcs: ["packaging/appimage.py", ...inputs],
    deps: ["//:plico-airhand"],
    out: `plico-airhand-${version}-linux-${platform.arch}.AppImage`,
    args: ["{src:0}", "{out}", platform.arch, "{dep:0}",
      ...inputs.map((_, i) => `{src:${i + 1}}`)],
  });
}
