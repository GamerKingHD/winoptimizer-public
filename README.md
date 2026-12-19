# WinOptimizer Free

WinOptimizer is a Windows system utility: disk cleanup, startup management,
system tweaks, hosts editing, repair diagnostics, process management, and
read-only disk analysis.

This repository contains **WinOptimizer Free**, the open-source community
edition. It is a complete, standalone application and builds without any
private dependency, credential, or network resource.

## RC5 performance

On a Windows system drive with 1.24 million files, a standard scan took
**3.55 seconds**, down from 25.75 seconds. Fresh HDD results varied.
[See the measurements, tradeoffs and test conditions](CHANGELOG.md).

![RC5 benchmark medians and a slower fresh HDD scan](docs/rc5.png)

The public exporter generated the RC4 baseline. RC5 includes changes
made in this repository. A future export must preserve those changes.

## Build from a clean clone

On Windows 10/11 x64, run this from a 64-bit shell in the checkout:

```powershell
.\build.bat --release
```

The first build needs internet access. The script reuses compatible tools
and installs missing prerequisites before compiling.

- Node.js `^26.12.1` or `^24.22.1` and npm `>=10 <12`. If needed, the
  build uses a private copy from `.nvmrc` under
  `%LOCALAPPDATA%\WinOptimizer\build-tools` without changing the system PATH.
- Locked frontend packages via `npm ci` on first use, after dependency
  changes, or when required packages are missing. This replaces `node_modules`.
- Microsoft C++ Build Tools and a Windows SDK. If missing, approve the
  Microsoft installer UAC prompt. Restart and rerun if requested.
- Rustup and the x64 MSVC Rust toolchain from `rust-toolchain.toml`
  (or nightly with `--nightly`). Cargo fetches locked crates automatically.

For local builds, run `.\build.bat` without flags. The default `release-fast`
profile caches incremental Rust work for the application. Vite builds into
a temporary directory and replaces `.build/frontend` only when the file
names or contents change. This lets Cargo reuse the embedded UI on Rust-only
edits. Keep the target directory between builds. Use `--release` for the
fully optimized distribution build.

Use `.\build.bat --frontend` to skip native setup. Use `.\build.bat --help`
for all modes. Standalone npm and Cargo commands require tools on your PATH.

The release output is `dist\winoptimizer.exe`. Individual steps:

```powershell
npm run build:frontend                 # Vite -> .build/frontend
cmd /c build.bat --release             # Rust release -> dist\winoptimizer.exe
npm run audit:public                   # source boundary audit
npm run verify:public                  # artifact leakage verification
```

## Tests

```powershell
npm run typecheck
npm test                               # vitest
```

## Layout

- `src/` — Vue 3 + TypeScript frontend
- `src-tauri/` — Rust application (Tauri v2)
- `scripts/` — boundary audit and artifact verification
- `third_party/` — vendored third-party tweak catalogue (MIT)

## Licensing

Licensed under the Apache License, Version 2.0. See `LICENSE` and `NOTICE`.
Third-party components are attributed in `NOTICE`.
