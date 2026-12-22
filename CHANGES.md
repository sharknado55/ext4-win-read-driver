# Changes from the original projects

All changes were made in December 2026.

| Folder | Original | Version |
| --- | --- | --- |
| `ext4-win-driver` | https://github.com/antimatter-studios/ext4-win-driver | v0.3.1 (4c41272) |
| `rust-fs-ext4` | https://github.com/antimatter-studios/rust-fs-ext4 | v0.9.0 (6fe4050) |
| `winfsp-fs-skeleton` | https://github.com/antimatter-studios/winfsp-fs-skeleton | v0.2.2 (6ebc683) |
| `winfsp-rs` | https://github.com/SnowflakePowered/winfsp-rs | 0cdd86a |

## ext4-win-driver

- Read-only: removed the write commands, the write side of the mount and `--rw`. Opening a file for writing is refused.
- Removed LUKS support, and extended attributes on mounted drives.
- Large folders are listed in full. Before, Windows was told the listing was complete after the first part.
- Names with characters Windows does not allow can be opened.
- WinFsp is loaded from its install folder.
- Only administrators and SYSTEM can start mounts through WinFsp.Launcher.
- Uses rust-fs-ext4 0.9.0 instead of 0.8.0.

## rust-fs-ext4

- `..` is found in indexed folders where Linux left an old checksum marker in the index block. Before, relative links in large folders were missing.

## winfsp-fs-skeleton

- Removed the code that writes to disks.
- Partition offsets and sizes are checked for overflow.

## winfsp-rs

- `fsctl.h`: a small change so bindgen can read the header with llvm-mingw.

## Left out

The original projects' tests, build automation, MSI installer, documentation, winget files and unused WinFsp DLLs are not included. The unit tests inside `ext4-win-driver/src` and `winfsp-fs-skeleton/src` are. The tests inside `rust-fs-ext4/src` need the original repository.
