import { http } from "anvix/http";
import { native, type PrebuiltSource } from "anvix/native";
import { binary, workspace as cargoWorkspace } from "anvix/cargo";
import { genRule, type Source } from "anvix/core";
import { host, target as platform } from "anvix/platform";
import { readToml } from "anvix/toml";
import { external } from "anvix/external";
import { app, archive } from "anvix/package";

cargoWorkspace({ locked: true, externalSources: ["airhand"] });

const { version } = (readToml("Cargo.toml") as { package: { version: string } }).package;
const windows = platform.os === "windows";
if (platform.os === "linux") {
  archive({
    name: "portable",
    out: `plico-airhand-${version}-${platform.os}-${platform.arch}.tar.gz`,
    prefix: "plico-airhand",
    files: {
      "plico-airhand": ":plico-airhand",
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

// This SDK targets the Debian 13 ABI. Keep it separate from distro builds.
if (host.triple === "x86_64-unknown-linux-gnu" && platform.triple === host.triple) {
  const lock = "packaging/gstreamer/debian13-amd64.toml";
  const { packages, system } = readToml(lock) as {
    packages: { url: `https://${string}`; sha256: string }[];
    system: string[];
  };
  const sourceLock = "packaging/gstreamer/sources.toml";
  const { sources } = readToml(sourceLock) as {
    sources: { base: `https://${string}`; files: Record<string, string> }[];
  };
  for (const { url } of packages) {
    const base = url.slice(0, url.lastIndexOf("/"));
    const version = url.slice(base.length + 1).split("_")[1];
    const dsc = base.slice(base.lastIndexOf("/") + 1) + "_" + version + ".dsc";
    if (!sources.some(group => group.base === base && group.files[dsc])) {
      throw new Error("Missing Debian source for " + url);
    }
  }
  const sourceFiles = sources.flatMap(({ base, files }, group) =>
    Object.entries(files).map(([out, sha256], index) => [
      out,
      http.file({ name: `gst-source-${group}-${index}`, urls: [`${base}/${out}`], sha256, out }),
    ] as const),
  );
  archive({
    name: "gst-sources",
    out: `plico-airhand-${version}-debian13-amd64-gst-sources.tar.gz`,
    prefix: "gstreamer-sources",
    files: {
      ...Object.fromEntries(sourceFiles),
      "sources.toml": sourceLock,
      "debian13-amd64.toml": lock,
      "README.md": "packaging/gstreamer/SOURCES.md",
    },
  });
  const deb = ({ url, sha256 }: typeof packages[number]): PrebuiltSource =>
    ({ format: "deb", urls: [url], sha256 });
  const lib = "lib/x86_64-linux-gnu";
  const gst = native.prebuilt({
    name: "gst-sdk",
    version: "1.26.2",
    sources: { [platform.triple]: [deb(packages[0]!), ...packages.slice(1).map(deb)] },
    stripPrefix: "usr",
    relocatePrefix: "/usr",
    includes: ["include/gstreamer-1.0"],
    libraryDirs: [lib],
    pkgConfigDirs: [`${lib}/pkgconfig`],
    runtime: {
      directory: lib,
      libraries: ["libgst*.so.*"],
      plugins: {
        [`${lib}/gstreamer-1.0`]: [
          "libgstaom.so", "libgstapp.so", "libgstcoreelements.so", "libgstvideoconvertscale.so",
          "libgstvideoparsersbad.so", "libgstlibav.so", "libgstva.so",
          "libgstnvcodec.so", "libgstpipewire.so",
        ],
      },
      licenses: packages.map(({ url }) => `share/doc/${url.split("/").pop()!.split("_")[0]}/copyright`),
    },
  });
  const tools = native.prebuilt({
    name: "elf-tools",
    version: "0.18.0-1.4",
    sources: {
      [platform.triple]: {
        format: "deb",
        urls: ["https://deb.debian.org/debian/pool/main/p/patchelf/patchelf_0.18.0-1.4_amd64.deb"],
        sha256: "1d39a7973504a4a5eb4101293cca142b83055a5a0f94e1d4286ded2563289b92",
      },
    },
  });
  binary({
    name: "gst-client", bin: "plico-airhand", locked: true,
    externalSources: ["airhand"], native: { libraries: [gst.library] },
  });
  const tree = app({
    name: "gst-runtime",
    binary: ":gst-client",
    executable: "plico-airhand",
    runtimeDeps: [gst],
    linux: {
      patchelf: tools.file({ name: "patch-elf", path: "usr/bin/patchelf" }),
      libraries: { system },
    },
  });
  archive({
    name: "gst-portable",
    out: `plico-airhand-${version}-debian13-amd64-gst.tar.gz`,
    prefix: "plico-airhand",
    tree,
    files: {
      "plico-airhand": "packaging/gstreamer/with-gstreamer",
      "libexec/gst-plugin-scanner": gst.file({
        name: "gst-scanner", path: `${lib}/gstreamer1.0/gstreamer-1.0/gst-plugin-scanner`,
      }),
      "licenses/LGPL-2.1": "packaging/gstreamer/LGPL-2.1",
      "licenses/packages.toml": lock,
      "licenses/Airhand-LICENSE": source.path("LICENSE"),
      "licenses/airhand-icons.LICENSE": "assets/airhand-icons.LICENSE",
      "README.md": "README.md",
    },
  });
}
