import { external } from "anvix/external";
import { platform } from "anvix/package";

// Native installers need the Cargo version, service hooks or Apple privacy keys.
const source = external("airhand");
const client = (path: string) => source.path("client/src-tauri/" + path);
const formats = {
  linux: { ext: "deb", inputs: ["linux.desktop", client("icons/128x128.png")] },
  windows: { ext: "exe", inputs: ["windows/Airhand.nsi", client("icons/icon.ico")] },
  macos: { ext: "dmg", inputs: [client("Info.plist"), client("icons/icon.icns"), client("Entitlements.plist")] },
};
const format = formats[platform.os as keyof typeof formats];
if (format) {
  genRule({
    name: "installer",
    tool: __host.os === "windows" ? "python" : "python3",
    srcs: ["installer.py", "//:manifest", source.path("LICENSE"), ...format.inputs],
    deps: ["//:plico-airhand"],
    out: `plico-airhand-${platform.os}-${platform.arch}.${format.ext}`,
    args: ["{src:0}", "{src:1}", "{dep:0}", "{src:2}", "{out}", platform.arch,
      ...format.inputs.map((_, i) => `{src:${i + 3}}`)],
  });
}
