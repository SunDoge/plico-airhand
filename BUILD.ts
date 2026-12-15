import { external } from "anvix/external";
import { archive, platform } from "anvix/package";

cargoWorkspace({ locked: true, externalSources: ["airhand"] });
fileGroup({ name: "manifest", srcs: ["Cargo.toml"] });

const windows = platform.os === "windows";
if (windows || platform.os === "linux") {
  archive({
    name: "portable",
    out: `plico-airhand-${platform.os}-${platform.arch}.${windows ? "zip" : "tar.gz"}`,
    prefix: "plico-airhand",
    files: {
      [windows ? "Airhand.exe" : "plico-airhand"]: ":plico-airhand",
      "README.md": "README.md",
      "Airhand-LICENSE": external("airhand").path("LICENSE"),
      "airhand-icons.LICENSE": "assets/airhand-icons.LICENSE",
    },
  });
}
