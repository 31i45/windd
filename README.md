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
- `cbs=BYTES` — conversion block size (used by `conv=block` / `conv=unblock`)
- `count=N` / `skip=N` / `seek=N` — with byte suffixes (`B`, `c`, `w`, `b`, `K`, `M`, `G`, ...)
- `iseek=N` / `oseek=N` — GNU aliases for `skip=` / `seek=`
- `status=none|noxfer|progress` — transfer statistics
- `conv=SYMBOL[,SYMBOL]...` — all 16 conversion symbols:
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
- `iflag=FLAGS` / `oflag=FLAGS` — I/O flags:
  - Implemented: `iflag=fullblock`, `iflag=skip_bytes`, `iflag=count_bytes`, `oflag=seek_bytes`, `oflag=append`
  - Raw-device I/O always uses `FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH`; `direct` is accepted but does not change how devices are opened
  - Accepted for GNU compatibility but currently no-ops: `nonblock`, `noatime`, `nocache`, `noctty`, `nofollow`, `directory`, and `oflag=dsync|sync` / `conv=fsync|fdatasync` (regular-file flushing behavior is not separately implemented)
  - Parsing still rejects flags in the wrong context (e.g. `fullblock` as `oflag`, `seek_bytes` as `iflag`)
- `--help` / `--version` — print usage / version and exit (`-h`, `-V`, and `/?` are also accepted)

### Non-standard extensions

- `--list` — list available block devices (physical disks, USB, etc.)
- `--verify` — read-back comparison after write; currently supports device targets only (regular-file targets return an error)
- `--decompress` — decompress `.gz`, `.zip`, `.xz`, `.bz2` input before writing; only active when the flag is passed explicitly (the format is auto-detected from the file extension)

### Win32 raw disk I/O

- `FILE_FLAG_NO_BUFFERING` — bypasses Windows cache manager, writes directly to USB controller
- `FILE_FLAG_WRITE_THROUGH` — always enabled for raw device handles: writes go straight to the device with no cache-manager write-behind. It is not toggled by `oflag=` or `conv=`.
- Volume lock + dismount — matches Rufus/balenaEtcher best practice
- Sector-aligned buffers via `_aligned_malloc`
- `IOCTL_DISK_UPDATE_PROPERTIES` — refresh partition table after write
- Elevation check — refuses to run without admin privileges when writing to devices

## Installation

### Easy install (recommended)

1. Download `windd_setup.exe` from the [releases page](https://github.com/31i45/windd/releases).
2. Run `windd_setup.exe` (it will request UAC elevation automatically).
3. Open a **new** terminal window.

`windd_setup.exe` is a single self-contained installer — the `windd.exe` binary is embedded into it at build time, so no separate file is needed. Run `windd_setup.exe --help` to see its usage.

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

`cargo build --release` must be run **twice**:

```bash
cargo build --release   # pass 1 — builds target/release/windd.exe
cargo build --release   # pass 2 — build.rs embeds windd.exe into windd_setup.exe
```

The first pass builds `windd.exe`. On the second pass, `build.rs` copies `target/release/windd.exe` into the embedded blob of `windd_setup.exe`. No `cargo clean` is needed between passes.

Outputs:

- `target/release/windd.exe` — the `dd` implementation
- `target/release/windd_setup.exe` — the self-contained installer

Minimum supported Rust version: **1.77.2** (from `Cargo.toml`).

## Testing

```bash
cargo build --release
pwsh -NoProfile -File tests/functional.ps1
```

The script runs 18 numbered functional cases (24 assertions total) covering basic copy, `bs`/`count`/`skip`/`seek`, `conv=` variants, status output, and `--help`/`--version`, in an isolated temporary directory. Raw-disk I/O and administrator-only behavior must be tested manually.

## Releasing

Push a version tag to build the Windows binaries and publish a GitHub Release:

```bash
git tag v0.1.3
git push origin v0.1.3
```

The workflow in [`.github/workflows/release.yml`](.github/workflows/release.yml) runs a two-pass release build (so `windd_setup.exe` embeds `windd.exe`), runs the functional tests, and attaches `windd.exe`, `windd_setup.exe`, and `SHA256SUMS.txt` to the release. Keep the tag and the version in `Cargo.toml` in sync.

## Dependencies

| Crate     | Purpose                                                  |
| --------- | -------------------------------------------------------- |
| `windows` | Win32 API (CreateFileW, WriteFile, DeviceIoControl, ...) |
| `flate2`  | .gz decompression                                        |
| `zip`     | .zip decompression                                       |
| `xz2`     | .xz decompression                                        |
| `bzip2`   | .bz2 decompression                                       |

The decompression crates (`flate2`, `zip`, `xz2`, `bzip2`) are only used by the `--decompress` path.

No Tauri, no serde, no tokio, no clap — just the bare minimum.

## Device path formats

`windd` accepts all common Windows device path formats as `of=`:

| Format        | Example                           | Description                     |
| ------------- | --------------------------------- | ------------------------------- |
| PhysicalDrive | `\\.\PhysicalDrive2`              | Whole disk (preferred)          |
| Drive letter  | `E:`                              | Auto-resolves to PhysicalDriveN |
| Win32 volume  | `\\.\E:`                          | Volume-level access             |
| NT native     | `\\?\Device\Harddisk3\Partition0` | chrysocome dd style             |

## Roadmap / TODO

These are **not implemented** — they are planned work:

- **CI + Rust tests** — add PR CI and Rust unit/integration tests; the release workflow runs the PowerShell functional script, but there is no PR validation yet.
- **I/O flags** — implement or explicitly reject the accepted-but-no-op flags (`nonblock`, `noatime`, `nocache`, `noctty`, `nofollow`, `directory`), and honor `oflag=dsync|sync` / `conv=fsync|fdatasync` for regular files.
- **`--verify` on files** — extend it to regular-file targets.
- **ZIP extraction** — `.zip` currently extracts only the first entry to a temp file; add entry selection and/or streaming extraction.
- **Release automation** — packaging (installer + SHA-256 checksums) is automated by `.github/workflows/release.yml` on `v*` tags; remaining work is code signing.

## License

MIT
