---
AIGC:
  ContentProducer: '001191110102MAD55U9H0F10002'
  ContentPropagator: '001191110102MAD55U9H0F10002'
  Label: '1'
  ProduceID: '0b56929d-5b20-402a-be4c-5cc2363517e2'
  PropagateID: '0b56929d-5b20-402a-be4c-5cc2363517e2'
  ReservedCode1: 'b2c4881f-4aae-4863-b5d8-42a00013893e'
  ReservedCode2: 'b2c4881f-4aae-4863-b5d8-42a00013893e'
---

# windd

A native Windows `dd` command — because the existing options all suck.

## Why?

| Tool                | Language | Last Update          | dd-compatible?                    | Raw disk I/O on Windows?                   |
| ------------------- | -------- | -------------------- | --------------------------------- | ------------------------------------------ |
| chrysocome dd       | Delphi   | 2010                 | Partial (no conv=/iflag=/status=) | Yes                                        |
| uutils/coreutils dd | Rust     | Active               | Yes (full)                        | **No** (std::fs only, no Win32 block I/O)  |
| dcfldd              | C        | Dead                 | Yes                               | Linux only                                 |
| **windd**           | Rust     | You're looking at it | Yes (full)                        | **Yes** (Win32 NO_BUFFERING + volume lock) |

`windd` combines a complete GNU dd compatible CLI with Win32 raw disk I/O — the thing no other Rust dd implementation has.

## Features

### Standard dd operands (GNU coreutils compatible)

- `if=FILE` / `of=FILE` — input/output file or device
- `bs=BYTES` / `ibs=BYTES` / `obs=BYTES` — block sizes
- `count=N` / `skip=N` / `seek=N` — with byte suffixes (`B`, `c`, `w`, `b`, `K`, `M`, `G`, ...)
- `status=none|noxfer|progress` — transfer statistics
- `conv=SYMBOL[,SYMBOL]...` — all 17 conversion symbols:
  - `ascii`, `ebcdic`, `ibm` — character set conversion
  - `block`, `unblock` — record padding
  - `lcase`, `ucase` — case conversion
  - `swab` — swap byte pairs
  - `noerror` — continue after read errors
  - `sync` — pad input blocks with NUL to ibs
  - `sparse` — seek past NUL blocks
  - `excl` — fail if output exists
  - `nocreat` — don't create output file
  - `notrunc` — don't truncate output file
  - `fdatasync`, `fsync` — flush before finishing
- `iflag=FLAGS` / `oflag=FLAGS` — I/O flags (`direct`, `dsync`, `sync`, `fullblock`, `append`)

### Non-standard extensions

- `--list` — list available block devices (physical disks, USB, etc.)
- `--verify` — read-back comparison after write
- `--decompress` — transparently decompress `.gz`, `.zip`, `.xz`, `.bz2` before writing

### Win32 raw disk I/O

- `FILE_FLAG_NO_BUFFERING` — bypasses Windows cache manager, writes directly to USB controller
- `FILE_FLAG_WRITE_THROUGH` — maps to `oflag=sync`/`conv=fsync`
- Volume lock + dismount — matches Rufus/balenaEtcher best practice
- Sector-aligned buffers via `_aligned_malloc`
- `IOCTL_DISK_UPDATE_PROPERTIES` — refresh partition table after write
- Elevation check — refuses to run without admin privileges when writing to devices

## Installation

### Easy install (recommended)

1. Download `windd_setup.exe` from the [releases page](releases).
2. Run `windd_setup.exe` (it will request UAC elevation automatically).
3. Open a **new** terminal window.

After installation, both `windd` and `dd` are available as system commands from any terminal (PowerShell, pwsh, cmd, Windows Terminal, etc.):

```
dd if=image.img of=\\.\PhysicalDrive2 bs=4M status=progress
```

The installer:

- Copies `windd.exe` to `C:\Program Files\windd\`
- Creates `dd.exe` as a **hard link** to `windd.exe` (when invoked as `dd`, it behaves exactly like GNU dd — same program name in messages, same behavior)
- Adds `C:\Program Files\windd` to the system `PATH`

### Uninstall

```
windd_setup.exe --uninstall
```

This removes `windd.exe`, `dd.exe`, the install directory, and the PATH entry.

### Manual install

If you prefer not to use the installer:

```bash
cargo build --release
# Copy target/release/windd.exe to a directory on your PATH
# Optionally rename or hard-link to dd.exe
```

## Usage

```
dd [OPERAND]... [OPTION]...
```

When invoked as `dd` (via the hard link), the program name in all messages is `dd`, matching GNU dd exactly. When invoked as `windd`, the program name is `windd`.

### Examples

List available drives:

```
dd --list
```

Write an image to a USB drive (run as Administrator):

```
dd if=ubuntu-22.04.img of=\\.\PhysicalDrive2 bs=4M status=progress
```

Write a compressed image (auto-decompress):

```
dd if=raspberry-pi.img.gz of=E: bs=4M --decompress --verify
```

Copy data through a pipe:

```
cat data.bin | dd of=output.bin bs=1M
```

Skip first 100 blocks, copy 50:

```
dd if=input.bin of=output.bin bs=512 skip=100 count=50
```

Convert to uppercase:

```
dd if=input.txt of=output.txt conv=ucase
```

Seek in output without truncating:

```
dd if=patch.bin of=target.bin bs=512 seek=100 conv=notrunc
```

## Building

```bash
cargo build --release
```

The resulting binary is `target/release/windd.exe`.

## Dependencies

| Crate     | Purpose                                                  |
| --------- | -------------------------------------------------------- |
| `windows` | Win32 API (CreateFileW, WriteFile, DeviceIoControl, ...) |
| `flate2`  | .gz decompression                                        |
| `zip`     | .zip decompression                                       |

No Tauri, no serde, no tokio, no clap — just the bare minimum.

## Device path formats

`windd` accepts all common Windows device path formats as `of=`:

| Format        | Example                           | Description                     |
| ------------- | --------------------------------- | ------------------------------- |
| PhysicalDrive | `\\.\PhysicalDrive2`              | Whole disk (preferred)          |
| Drive letter  | `E:`                              | Auto-resolves to PhysicalDriveN |
| Win32 volume  | `\\.\E:`                          | Volume-level access             |
| NT native     | `\\?\Device\Harddisk3\Partition0` | chrysocome dd style             |

## License

MIT
<<<<<<< HEAD
=======

> AI生成
>>>>>>> eaff5a9 (chore: remove AIGC metadata from README, untrack exe files)

> AI生成