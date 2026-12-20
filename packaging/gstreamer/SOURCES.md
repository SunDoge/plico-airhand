# Rebuilding the Debian 13 GStreamer runtime

This archive includes the Debian source packages for the GStreamer and PipeWire
binaries in the matching Airhand archive. The binary package URLs and checksums
are in debian13-amd64.toml. Source hashes are in sources.toml. Each .dsc lists
its upstream tarball and Debian patches, including debian/rules.

On Debian 13, install dpkg-dev, build-essential and the Build-Depends listed
in the .dsc. Extract each package in this directory with
`dpkg-source -x NAME.dsc`. In the extracted directory run
`dpkg-buildpackage -b -uc -us`. Use the same versions and amd64 architecture
as the binary manifest. To use rebuilt libraries, extract the .deb files with
`dpkg-deb -x`, copy compatible shared libraries and plugins into the unpacked
application's lib/ and lib/gstreamer-1.0/ directories and start the top-level
plico-airhand script. The application does not check library signatures.

The matching Airhand release tag contains BUILD.ts and the launcher under
packaging/gstreamer. Run `mise install` and `mise exec -- anvix package :gst-portable`
to repeat the original assembly. Anvix sets relative ELF search paths with
patchelf. See the binary archive's licenses/ directory for copyright and
license notices and libraries.json for the list of system and bundled libraries.
