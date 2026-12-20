#!/usr/bin/env bash
# Verify the extracted release without relying on a globally installed GStreamer.
set -euo pipefail
cd "${1:-dist}"
sha256sum --check *-gst.tar.gz.sha256 *-gst-sources.tar.gz.sha256
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar -xzf ./*-gst.tar.gz -C "$tmp"
tar -xzf ./*-gst-sources.tar.gz -C "$tmp"
root="$tmp/plico-airhand"
test -x "$root/plico-airhand"
test -x "$root/bin/plico-airhand"
test -x "$root/libexec/gst-plugin-scanner"
cmp "$root/licenses/packages.toml" "$tmp/gstreamer-sources/debian13-amd64.toml"
(
  cd "$tmp/gstreamer-sources"
  for dsc in ./*.dsc; do
    dpkg-source --no-check -x "$dsc"
  done
)
export LD_LIBRARY_PATH="$root/lib"
ldd "$root/bin/plico-airhand" "$root/libexec/gst-plugin-scanner" \
  "$root"/lib/gstreamer-1.0/*.so > "$tmp/imports"
awk -v lib="$root/lib/" '
  /not found/ || ($1 ~ /^libgst/ && $2 == "=>" && index($3,lib) != 1) {print; bad=1}
  END {exit bad}
' "$tmp/imports"

"$root/plico-airhand" --check-video
