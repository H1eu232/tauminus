// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Builds the guard helper for the hosts it runs on (ADR 0045): static
//! musl binaries for Linux and binaries that link only `libSystem` for
//! macOS, each under 3 MiB, with the build paths remapped so the same
//! source gives the same bytes on any checkout.
//!
//! The checks read the binaries' own headers, so a build that picks up a
//! dynamic loader, a shared library or a larger size fails here rather than
//! on a host.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

const HELP: &str = "\
usage: cargo xtask guard-helper [<target>...]

Builds tauminus-guard with the guard-helper profile for each target, checks
it, and copies it to <target dir>/guard-helper-dist/tauminus-guard-<target>.
Without targets it builds the two Linux musl targets on Linux and the two
macOS targets on macOS. Musl targets link with rust-lld unless
CARGO_TARGET_<TRIPLE>_LINKER names another linker.";

/// Every target the helper ships for.
const TARGETS: &[&str] = &[
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

/// The largest helper a host gets.
const MAX_SIZE: u64 = 3 << 20;

/// The one library a macOS helper may load.
const LIB_SYSTEM: &str = "/usr/lib/libSystem.B.dylib";

pub(crate) fn run(args: &[String], root: &Path) -> Result<()> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        #[expect(clippy::print_stdout, reason = "help text is the output")]
        {
            println!("{HELP}");
        }
        return Ok(());
    }
    let targets: Vec<&str> = if args.is_empty() {
        if cfg!(target_os = "linux") {
            TARGETS[..2].to_vec()
        } else if cfg!(target_os = "macos") {
            TARGETS[2..].to_vec()
        } else {
            bail!("guard-helper builds on Linux or macOS; name the targets to build elsewhere")
        }
    } else {
        args.iter().map(String::as_str).collect()
    };
    for target in &targets {
        ensure!(
            TARGETS.contains(target),
            "unknown target `{target}`\n\n{HELP}"
        );
    }
    let target_dir =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    // Beside, not inside, the folder cargo keeps for the profile itself.
    let out = target_dir.join("guard-helper-dist");
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    for target in targets {
        build(root, &target_dir, target)?;
        let built = target_dir
            .join(target)
            .join("guard-helper")
            .join("tauminus-guard");
        let bytes =
            std::fs::read(&built).with_context(|| format!("reading {}", built.display()))?;
        check(target, &bytes).with_context(|| format!("checking {}", built.display()))?;
        let copy = out.join(format!("tauminus-guard-{target}"));
        std::fs::write(&copy, &bytes).with_context(|| format!("writing {}", copy.display()))?;
        executable(&copy)?;
        #[expect(clippy::print_stdout, reason = "the digests are the output")]
        {
            println!(
                "{}  {} ({} bytes)",
                sha256(&bytes),
                copy.display(),
                bytes.len()
            );
        }
    }
    Ok(())
}

fn build(root: &Path, target_dir: &Path, target: &str) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.current_dir(root).args([
        "build",
        "--locked",
        "--package",
        "tauminus-guard",
        "--bin",
        "tauminus-guard",
        "--profile",
        "guard-helper",
        "--target",
        target,
    ]);
    // The binary is read back from this folder, so cargo must not pick
    // another one from a config file.
    command.arg("--target-dir").arg(target_dir);
    // Paths of this checkout and of the registry would end up in panic
    // locations; remapped, two checkouts build the same bytes. These flags
    // replace RUSTFLAGS, which would otherwise win over them.
    let cargo_home =
        std::env::var_os("CARGO_HOME").map_or_else(|| home().join(".cargo"), PathBuf::from);
    let mut flags = vec![
        format!("--remap-path-prefix={}=/tauminus", root.display()),
        format!("--remap-path-prefix={}=/cargo", cargo_home.display()),
        "-Dwarnings".to_owned(),
    ];
    // The libc crate asks for libiconv on Apple targets; the helper calls
    // none of it, so the linker drops the library and only libSystem stays.
    if target.ends_with("-apple-darwin") {
        flags.push("-Clink-arg=-Wl,-dead_strip_dylibs".to_owned());
    }
    command
        .env_remove("RUSTFLAGS")
        .env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"));
    let linker = format!(
        "CARGO_TARGET_{}_LINKER",
        target.to_ascii_uppercase().replace('-', "_")
    );
    if target.ends_with("-musl") && std::env::var_os(&linker).is_none() {
        command.env(&linker, "rust-lld");
    }
    let status = command
        .status()
        .with_context(|| format!("failed to start {command:?}"))?;
    ensure!(status.success(), "{command:?} failed with {status}");
    Ok(())
}

#[cfg(unix)]
fn executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting the mode of {}", path.display()))
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as the Unix version"
)]
fn executable(_: &Path) -> Result<()> {
    Ok(())
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Checks the size, the format and the architecture of a built helper, and
/// that it loads nothing a host may lack.
fn check(target: &str, bytes: &[u8]) -> Result<()> {
    let size = bytes.len() as u64;
    ensure!(
        size < MAX_SIZE,
        "{size} bytes, over the {MAX_SIZE} byte limit"
    );
    let arch = target.split('-').next().unwrap_or_default();
    if target.ends_with("-linux-musl") {
        check_elf(arch, bytes)
    } else {
        check_mach_o(arch, bytes)
    }
}

/// A 64-bit little-endian ELF of `arch` with no program interpreter and no
/// needed library. O(p + d) for p program headers and d dynamic entries.
fn check_elf(arch: &str, bytes: &[u8]) -> Result<()> {
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    const DT_NULL: u64 = 0;
    const DT_NEEDED: u64 = 1;
    let read = Reader(bytes);
    ensure!(
        bytes.starts_with(b"\x7fELF\x02\x01"),
        "not a 64-bit little-endian ELF"
    );
    let machine = read.u16(0x12)?;
    let expected = match arch {
        "x86_64" => 0x3e,
        "aarch64" => 0xb7,
        _ => bail!("no ELF machine for {arch}"),
    };
    ensure!(
        machine == expected,
        "ELF machine {machine:#x}, expected {expected:#x}"
    );
    let table = read.usize64(0x20)?;
    let entry = usize::from(read.u16(0x36)?);
    let count = usize::from(read.u16(0x38)?);
    for index in 0..count {
        let header = index
            .checked_mul(entry)
            .and_then(|at| at.checked_add(table))
            .context("a program header past the address space")?;
        match read.u32(header)? {
            PT_INTERP => bail!("has a program interpreter, so it is not static"),
            PT_DYNAMIC => {
                let start = read.usize64(header.checked_add(0x08).context("overflow")?)?;
                let size = read.usize64(header.checked_add(0x20).context("overflow")?)?;
                let end = start
                    .checked_add(size)
                    .context("a dynamic table past the address space")?;
                for offset in (start..end).step_by(16) {
                    match read.u64(offset)? {
                        DT_NULL => break,
                        DT_NEEDED => bail!("needs a shared library, so it is not static"),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// A 64-bit Mach-O executable of `arch` whose only library is `libSystem`.
/// O(c) for c load commands.
fn check_mach_o(arch: &str, bytes: &[u8]) -> Result<()> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 2;
    const LC_REQ_DYLD: u32 = 0x8000_0000;
    const LIBRARY_COMMANDS: &[u32] = &[
        0x0c,               // LC_LOAD_DYLIB
        0x18 | LC_REQ_DYLD, // LC_LOAD_WEAK_DYLIB
        0x1f | LC_REQ_DYLD, // LC_REEXPORT_DYLIB
        0x20,               // LC_LAZY_LOAD_DYLIB
        0x23 | LC_REQ_DYLD, // LC_LOAD_UPWARD_DYLIB
    ];
    let read = Reader(bytes);
    ensure!(
        read.u32(0)? == MH_MAGIC_64,
        "not a 64-bit little-endian Mach-O"
    );
    let cpu = read.u32(4)?;
    let expected = match arch {
        "x86_64" => 0x0100_0007,
        "aarch64" => 0x0100_000c,
        _ => bail!("no Mach-O CPU type for {arch}"),
    };
    ensure!(
        cpu == expected,
        "Mach-O CPU type {cpu:#x}, expected {expected:#x}"
    );
    ensure!(read.u32(12)? == MH_EXECUTE, "not an executable");
    let count = read.u32(16)?;
    let mut offset = 32;
    let mut libraries = Vec::new();
    for _ in 0..count {
        let command = read.u32(offset)?;
        let size = usize::try_from(read.u32(offset + 4)?)?;
        let next = offset
            .checked_add(size)
            .context("a load command past the address space")?;
        ensure!(size >= 8, "a load command of {size} bytes");
        if LIBRARY_COMMANDS.contains(&command) {
            let name = offset
                .checked_add(usize::try_from(read.u32(offset + 8)?)?)
                .context("a library name past the address space")?;
            let end = next.min(bytes.len());
            let field = bytes
                .get(name..end)
                .context("a library name past its command")?;
            let length = field.iter().position(|&b| b == 0).unwrap_or(field.len());
            libraries.push(String::from_utf8_lossy(&field[..length]).into_owned());
        }
        offset = next;
    }
    ensure!(
        libraries.iter().all(|library| library == LIB_SYSTEM),
        "links {libraries:?}; only {LIB_SYSTEM} is allowed"
    );
    Ok(())
}

/// Little-endian reads that fail past the end instead of panicking.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&self, offset: usize) -> Result<[u8; N]> {
        offset
            .checked_add(N)
            .and_then(|end| self.0.get(offset..end))
            .and_then(|slice| slice.try_into().ok())
            .with_context(|| format!("truncated at offset {offset:#x}"))
    }

    fn u16(&self, offset: usize) -> Result<u16> {
        self.bytes(offset).map(u16::from_le_bytes)
    }

    fn u32(&self, offset: usize) -> Result<u32> {
        self.bytes(offset).map(u32::from_le_bytes)
    }

    fn u64(&self, offset: usize) -> Result<u64> {
        self.bytes(offset).map(u64::from_le_bytes)
    }

    fn usize64(&self, offset: usize) -> Result<usize> {
        Ok(usize::try_from(self.u64(offset)?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::{LIB_SYSTEM, MAX_SIZE, check};

    /// An ELF header for `x86_64` with program headers at 64, one of type
    /// `kind` whose contents are `body` at offset 0x100.
    fn elf(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0_u8; 0x100];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[0x12..0x14].copy_from_slice(&0x3e_u16.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&64_u64.to_le_bytes());
        bytes[0x36..0x38].copy_from_slice(&56_u16.to_le_bytes());
        bytes[0x38..0x3a].copy_from_slice(&1_u16.to_le_bytes());
        bytes[64..68].copy_from_slice(&kind.to_le_bytes());
        bytes[72..80].copy_from_slice(&0x100_u64.to_le_bytes());
        bytes[96..104].copy_from_slice(&(body.len() as u64).to_le_bytes());
        bytes.extend_from_slice(body);
        bytes
    }

    fn dynamic(tags: &[u64]) -> Vec<u8> {
        tags.iter()
            .flat_map(|tag| [tag.to_le_bytes(), 0_u64.to_le_bytes()])
            .flatten()
            .collect()
    }

    const MUSL: &str = "x86_64-unknown-linux-musl";

    #[test]
    fn a_static_elf_passes() {
        // DT_FLAGS then DT_NULL, then a DT_NEEDED past the end of the table.
        assert!(check(MUSL, &elf(2, &dynamic(&[0x1e, 0, 1]))).is_ok());
        assert!(check(MUSL, &elf(1, &[])).is_ok());
    }

    #[test]
    fn a_dynamic_elf_fails() {
        let interp = check(MUSL, &elf(3, b"/lib/ld-musl-x86_64.so.1\0")).unwrap_err();
        assert!(interp.to_string().contains("interpreter"), "{interp}");
        let needed = check(MUSL, &elf(2, &dynamic(&[0x1e, 1, 0]))).unwrap_err();
        assert!(needed.to_string().contains("shared library"), "{needed}");
    }

    #[test]
    fn the_wrong_architecture_or_format_fails() {
        assert!(check("aarch64-unknown-linux-musl", &elf(1, &[])).is_err());
        assert!(check(MUSL, b"\x7fELF").is_err());
        assert!(check(MUSL, &[]).is_err());
        assert!(check("x86_64-apple-darwin", &elf(1, &[])).is_err());
    }

    #[test]
    fn offsets_that_overflow_fail_instead_of_wrapping() {
        let mut dynamic = elf(2, &[]);
        dynamic[72..80].copy_from_slice(&u64::MAX.to_le_bytes());
        dynamic[96..104].copy_from_slice(&16_u64.to_le_bytes());
        assert!(check(MUSL, &dynamic).is_err());
    }

    #[test]
    fn three_mebibytes_is_too_large() {
        let mut bytes = elf(1, &[]);
        bytes.resize(usize::try_from(MAX_SIZE).unwrap() - 1, 0);
        assert!(check(MUSL, &bytes).is_ok());
        bytes.push(0);
        assert!(
            check(MUSL, &bytes)
                .unwrap_err()
                .to_string()
                .contains("limit")
        );
    }

    /// A Mach-O arm64 executable that loads `libraries` with `command`.
    fn mach_o(command: u32, libraries: &[&str]) -> Vec<u8> {
        let mut commands = Vec::new();
        for library in libraries {
            let mut name = library.as_bytes().to_vec();
            name.push(0);
            name.resize(name.len().next_multiple_of(8), 0);
            let size = u32::try_from(24 + name.len()).unwrap();
            for word in [command, size, 24, 2, 0, 0] {
                commands.extend_from_slice(&word.to_le_bytes());
            }
            commands.extend_from_slice(&name);
        }
        // An LC_UUID beside them, which is not a library.
        commands.extend_from_slice(&0x1b_u32.to_le_bytes());
        commands.extend_from_slice(&24_u32.to_le_bytes());
        commands.extend_from_slice(&[0; 16]);
        let count = u32::try_from(libraries.len() + 1).unwrap();
        let mut bytes = Vec::new();
        for word in [0xfeed_facf, 0x0100_000c, 0, 2, count, 0, 0, 0] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(&commands);
        bytes
    }

    const MAC: &str = "aarch64-apple-darwin";

    #[test]
    fn a_mach_o_with_lib_system_only_passes() {
        assert!(check(MAC, &mach_o(0x0c, &[LIB_SYSTEM])).is_ok());
        assert!(check(MAC, &mach_o(0x0c, &[])).is_ok());
    }

    #[test]
    fn a_mach_o_with_another_library_fails() {
        let other = "/opt/homebrew/lib/libz.1.dylib";
        assert!(check(MAC, &mach_o(0x0c, &[LIB_SYSTEM, other])).is_err());
        assert!(check(MAC, &mach_o(0x8000_0018, &[other])).is_err());
        assert!(check(MAC, &mach_o(0x20, &[other])).is_err());
    }

    #[test]
    fn a_mach_o_of_another_cpu_or_cut_short_fails() {
        assert!(check("x86_64-apple-darwin", &mach_o(0x0c, &[LIB_SYSTEM])).is_err());
        let bytes = mach_o(0x0c, &[LIB_SYSTEM]);
        assert!(check(MAC, &bytes[..40]).is_err());
    }
}
