# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.4](https://github.com/SunDoge/plico-airhand/compare/v0.2.3...v0.2.4) - 2026-12-20

### Added

- *(windows)* isolate PlicoAirhand and offer per-user or system installation

### Other

- package Linux deb and AppImage with system GStreamer
- sign GStreamer modules as macOS app plug-ins
- put GStreamer notices in macOS app resources for code signing
- prepare patched Airhand sources on Linux for Windows releases
- resume release-plz drafts after Windows and macOS packaging fixes

## [0.2.3](https://github.com/SunDoge/plico-airhand/releases/tag/v0.2.3) - 2026-12-20

### Added

- unify desktop video decoding and bundle GStreamer with Anvix
- add native remote terminal sessions
- align Airhand UI with Tauri and add light mode
- upgrade plico-airhand to Airhand v10 and GStreamer

### Other

- make fetched Airhand sources available to release-plz temporary checkouts
- upgrade Plico to 0.10 and publish macOS apps with Anvix 0.3.1
- upgrade Anvix and automate multiplatform releases with release-plz
- Upgrade Airhand to 0.4.7 and fix relay switching and window cleanup
- upgrade to Plico 0.9 and manage patched Airhand with Anvix
- Initial Plico Airhand implementation
