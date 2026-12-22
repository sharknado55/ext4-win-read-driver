# ext4-win-read-driver

See your Linux ext4 drives in Windows, read-only. Plugged-in and built-in ext4 partitions appear as normal drive letters.

This is a modified, read-only version of [ext4-win-driver](https://github.com/antimatter-studios/ext4-win-driver) by Christopher Thomas / Antimatter Studios, who wrote most of this code. It is not made or supported by them. Please report problems with this version here, not to them.

## What it does

- Mounts ext4 partitions automatically, at startup and when a drive is plugged in.
- Never writes to them. The code that writes has been removed from the driver, and the disk is opened without write access.
- Reads a drive that was not shut down cleanly by replaying its journal in memory only.

## Before you install

- **Every Windows account and program on the PC can read everything on the mounted drives.** Linux file permissions are not applied. That includes SSH keys and password hashes.
- Encrypted (LUKS) partitions are not supported.
- Links whose target does not exist are not shown.
- Characters Windows does not allow in names, such as `:`, are shown as a stand-in symbol. The files open normally.
- The program is not code-signed, so Windows may warn about it.
- It has been tested on one PC: Windows 10 Pro 22H2 x64 with one EndeavourOS partition. Mounting after a reboot has not been tested. There is no ARM64 build.

## Install

1. Install [WinFsp](https://winfsp.dev/rel/) 2.2 or later.
2. Remove the original ext4-win-driver if you have it. The two cannot be installed together.
3. Unzip the release. In that folder, open PowerShell as administrator and run:

   ```powershell
   powershell -ExecutionPolicy Bypass -File .\install.ps1
   ```

To remove it, run `uninstall.ps1` the same way. WinFsp stays installed.

## Use without installing

```powershell
.\ext4.exe parts disk.img
.\ext4.exe ls disk.img /etc --part 1
.\ext4.exe mount disk.img --drive X: --part 1
```

## Build

You need Rust 1.89 or later for `x86_64-pc-windows-gnullvm`, [llvm-mingw](https://github.com/mstorsjo/llvm-mingw) on `PATH`, and `LIBCLANG_PATH` pointing at a folder with `libclang.dll`. All dependencies that are not on crates.io are in this repository.

```powershell
cd ext4-win-driver
cargo test --features mount,service
cargo build --release --features mount,service
```

It was built with Rust 1.92.0, llvm-mingw 20260421 and libclang 18.1.1. If libclang is older than the llvm-mingw headers, bindgen fails on the AVX headers. Setting this first avoids it:

```powershell
$env:BINDGEN_EXTRA_CLANG_ARGS = '-D__IMMINTRIN_H -D__X86INTRIN_H -D__EMMINTRIN_H -D__XMMINTRIN_H -D__MMINTRIN_H'
```

## Licence

GPL-3.0-or-later, the same as the original; see [LICENSE](LICENSE). The ext4 library in `rust-fs-ext4` is MIT and winfsp-rs is GPL-3.0. Each folder has its own licence file. [CHANGES.md](CHANGES.md) lists what was changed. There is no warranty.

This program uses [WinFsp - Windows File System Proxy](https://github.com/winfsp/winfsp), Copyright (C) Bill Zissimopoulos.
