"""Export the native Anvix artifacts for one release runner."""

import argparse
import hashlib
import json
import platform
import shutil
import subprocess
import tomllib
from pathlib import Path

repo = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser()
parser.add_argument("--target", help="Rust target triple (defaults to host)")
parser.add_argument("--out-dir", type=Path, default=repo / "dist")
options = parser.parse_args()
version = tomllib.loads((repo / "Cargo.toml").read_text(encoding="utf-8"))["package"][
    "version"
]
output = options.out_dir.resolve()
output.mkdir(parents=True, exist_ok=True)
flags = ["--target", options.target] if options.target else []
targets = ["//packaging:installer"]
if platform.system() != "Darwin":
    targets.append("//:portable")
result = subprocess.run(
    ["anvix", "build", "--release", "--json", *flags, *targets],
    cwd=repo,
    stdout=subprocess.PIPE,
    text=True,
    check=True,
)
for line in result.stdout.splitlines():
    event = json.loads(line)
    if event["type"] != "artifact" or event["label"] not in targets:
        continue
    targets.remove(event["label"])
    source = Path(event["path"])
    dest = output / source.name.replace(
        "plico-airhand-", f"plico-airhand-{version}-", 1
    )
    shutil.copyfile(source, dest)
    with dest.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    dest.with_name(dest.name + ".sha256").write_text(
        f"{digest}  {dest.name}\n", newline="\n"
    )
    print(dest)
if targets:
    raise RuntimeError(f"Missing Anvix artifacts: {targets}")
