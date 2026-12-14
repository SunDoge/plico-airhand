import { external } from "anvix/external";

// Cargo path dependencies need a stable directory across Anvix snapshots.
const manifest = external("airhand").path("Cargo.toml");
const windows = __host.os === "windows";
const airhand = tool_build({
  out: "airhand.path",
  name: "airhand",
  srcs: windows ? [manifest, "tools/airhand.ps1"] : [manifest],
  tool: windows ? "powershell.exe" : "sh",
  args: windows
    ? ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "{src:1}", "{src:0}", "{out}"]
    : ["-ec", `
        tree=$(dirname "$1")
        link=.anvix/airhand
        if [ "$(readlink "$link" || true)" != "$PWD/$tree" ]; then
          ln -sfn "$PWD/$tree" "$link"
        fi
        echo "$tree" > "$2"
      `, "airhand", "{src:0}", "{out}"],
});

const app = { package: "plico-airhand", locked: true, deps: [airhand] } as const;
cargo_binary({ ...app, name: "plico-airhand", bin: "plico-airhand" });
cargo_test({ ...app, name: "plico-airhand.test" });
