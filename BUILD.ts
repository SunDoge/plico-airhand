import { workspace as cargoWorkspace } from "anvix/cargo";
import { genRule } from "anvix/core";
import { host, target as platform } from "anvix/platform";
import { readToml } from "anvix/toml";
import { external } from "anvix/external";
import { archive } from "anvix/package";

cargoWorkspace({ locked: true, externalSources: ["airhand"] });

const { version } = (readToml("Cargo.toml") as { package: { version: string } }).package;
const windows = platform.os === "windows";
if (windows || platform.os === "linux") {
  archive({
    name: "portable",
    out: `plico-airhand-${version}-${platform.os}-${platform.arch}.${windows ? "zip" : "tar.gz"}`,
    prefix: "plico-airhand",
    files: {
      [windows ? "Airhand.exe" : "plico-airhand"]: ":plico-airhand",
      "README.md": "README.md",
      "Airhand-LICENSE": external("airhand").path("LICENSE"),
      "airhand-icons.LICENSE": "assets/airhand-icons.LICENSE",
    },
  });
}

// Native installers need the Cargo version, service hooks or Apple privacy keys.
const source = external("airhand");
const client = (path: string) => source.path("client/src-tauri/" + path);
const formats = {
  linux: { ext: "deb", inputs: ["packaging/linux.desktop", client("icons/128x128.png")] },
  windows: { ext: "exe", inputs: ["packaging/windows/Airhand.nsi", client("icons/icon.ico")] },
  macos: { ext: "dmg", inputs: [client("Info.plist"), client("icons/icon.icns"), client("Entitlements.plist")] },
};
const format = formats[platform.os as keyof typeof formats];
if (format) {
  genRule({
    name: "installer",
    package: true,
    tool: host.os === "windows" ? "python" : "python3",
    srcs: ["packaging/installer.py", "Cargo.toml", source.path("LICENSE"), ...format.inputs],
    deps: ["//:plico-airhand"],
    out: `plico-airhand-${version}-${platform.os}-${platform.arch}.${format.ext}`,
    args: ["{src:0}", "{src:1}", "{dep:0}", "{src:2}", "{out}", platform.arch,
      ...format.inputs.map((_, i) => `{src:${i + 3}}`)],
  });
}
