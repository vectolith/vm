//! Host platform selection for QEMU.
//!
//! This module is the one place that knows the host architecture, which
//! emulator binary that implies, which firmware the guest needs, and what the
//! qemu argv looks like. Everything here is pure: paths are injected, nothing
//! probes hardware except through the explicit functions below, so the unit
//! tests run on a host with no KVM and no qemu installed.
//!
use std::{
    ffi::{CStr, OsStr},
    fmt, fs, io,
    os::{fd::AsRawFd, unix::fs::FileTypeExt},
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The host architecture, read once. Only the two the project targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostArch {
    X86_64,
    Aarch64,
}

impl HostArch {
    /// Detects the running Linux host architecture once per process.
    ///
    /// uname is used instead of Rust's compile-time target constant so a
    /// cross-compiled binary cannot silently select the wrong QEMU backend.
    pub fn detect() -> Self {
        static HOST_ARCH: OnceLock<HostArch> = OnceLock::new();
        *HOST_ARCH.get_or_init(|| {
            let mut uts = unsafe { std::mem::zeroed::<libc::utsname>() };
            let result = unsafe { libc::uname(&mut uts) };
            if result != 0 {
                panic!(
                    "failed to detect host architecture with uname: {}",
                    io::Error::last_os_error()
                );
            }
            let machine = unsafe { CStr::from_ptr(uts.machine.as_ptr()) }.to_string_lossy();
            Self::from_machine_name(&machine).unwrap_or_else(|| {
                panic!("unsupported host architecture reported by uname: {machine}")
            })
        })
    }

    fn from_machine_name(machine: &str) -> Option<Self> {
        match machine {
            "x86_64" => Some(HostArch::X86_64),
            "aarch64" => Some(HostArch::Aarch64),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            HostArch::X86_64 => "x86_64",
            HostArch::Aarch64 => "aarch64",
        }
    }

    /// The emulator binary this arch needs.
    pub fn emulator_binary(self) -> &'static str {
        match self {
            HostArch::X86_64 => "qemu-system-x86_64",
            HostArch::Aarch64 => "qemu-system-aarch64",
        }
    }

    /// The Debian/Ubuntu package that provides that binary.
    pub fn emulator_package(self) -> &'static str {
        match self {
            HostArch::X86_64 => "qemu-system-x86",
            HostArch::Aarch64 => "qemu-system-arm",
        }
    }

    /// The Debian/Ubuntu package that provides the UEFI firmware.
    pub fn firmware_package(self) -> &'static str {
        match self {
            HostArch::X86_64 => "ovmf",
            HostArch::Aarch64 => "qemu-efi-aarch64",
        }
    }

    /// The guest machine type. Never send x86-only flags to the arm emulator.
    pub fn machine_type(self) -> &'static str {
        match self {
            HostArch::X86_64 => "q35",
            HostArch::Aarch64 => "virt",
        }
    }

    /// Where the distro puts its UEFI code image, by arch.
    pub fn firmware_candidates(self) -> &'static [&'static str] {
        match self {
            HostArch::X86_64 => &[
                "/usr/share/OVMF/OVMF_CODE_4M.fd",
                "/usr/share/OVMF/OVMF_CODE.fd",
                "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
            ],
            HostArch::Aarch64 => &[
                "/usr/share/AAVMF/AAVMF_CODE.fd",
                "/usr/share/AAVMF/AAVMF_CODE.ms.fd",
                "/usr/share/edk2/aarch64/QEMU_EFI.fd",
            ],
        }
    }

    /// Matching UEFI code and variable-store template pairs. Keep these
    /// ordered together: OVMF 2 MiB and 4 MiB variable stores are not
    /// interchangeable, and secure-boot variants must not be mixed.
    pub fn firmware_pairs(self) -> &'static [(&'static str, &'static str)] {
        match self {
            HostArch::X86_64 => &[
                (
                    "/usr/share/OVMF/OVMF_CODE_4M.fd",
                    "/usr/share/OVMF/OVMF_VARS_4M.fd",
                ),
                (
                    "/usr/share/OVMF/OVMF_CODE.fd",
                    "/usr/share/OVMF/OVMF_VARS.fd",
                ),
                (
                    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
                    "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
                ),
            ],
            HostArch::Aarch64 => &[
                (
                    "/usr/share/AAVMF/AAVMF_CODE.fd",
                    "/usr/share/AAVMF/AAVMF_VARS.fd",
                ),
                (
                    "/usr/share/edk2/aarch64/QEMU_EFI.fd",
                    "/usr/share/edk2/aarch64/QEMU_VARS.fd",
                ),
            ],
        }
    }

    /// Writable UEFI variable-store templates, copied per VM before first boot.
    pub fn firmware_vars_candidates(self) -> &'static [&'static str] {
        match self {
            HostArch::X86_64 => &[
                "/usr/share/OVMF/OVMF_VARS_4M.fd",
                "/usr/share/OVMF/OVMF_VARS.fd",
                "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
            ],
            HostArch::Aarch64 => &[
                "/usr/share/AAVMF/AAVMF_VARS.fd",
                "/usr/share/AAVMF/AAVMF_VARS.ms.fd",
                "/usr/share/edk2/aarch64/QEMU_VARS.fd",
            ],
        }
    }
}

impl fmt::Display for HostArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub enum PlatformError {
    EmulatorMissing {
        arch: HostArch,
        binary: &'static str,
        package: &'static str,
        searched: PathBuf,
    },
    FirmwareMissing {
        arch: HostArch,
        package: &'static str,
        searched: Vec<PathBuf>,
    },
    KvmUnavailable {
        path: PathBuf,
        failed_checks: Vec<String>,
    },
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlatformError::EmulatorMissing {
                arch,
                binary,
                package,
                searched,
            } => write!(
                f,
                "no qemu emulator for host arch {arch}: {binary} not found in {} - install the {package} package",
                searched.display()
            ),
            PlatformError::FirmwareMissing {
                arch,
                package,
                searched,
            } => {
                let paths: Vec<String> = searched.iter().map(|p| p.display().to_string()).collect();
                write!(
                    f,
                    "no UEFI firmware for host arch {arch}: looked for {} - install the {package} package",
                    paths.join(", ")
                )
            }
            PlatformError::KvmUnavailable {
                path,
                failed_checks,
            } => write!(
                f,
                "KVM is required and unavailable at {}: {}",
                path.display(),
                failed_checks.join("; ")
            ),
        }
    }
}

impl std::error::Error for PlatformError {}

/// Resolves the emulator binary for `arch` inside `bindir`.
///
/// No fallback: a missing binary is an error naming the package that provides
/// it, never a silent attempt with another emulator.
pub fn resolve_emulator(arch: HostArch, bindir: &Path) -> Result<PathBuf, PlatformError> {
    resolve_emulator_in_path(arch, bindir.as_os_str())
}

/// Resolve the selected emulator from an injected PATH value. Keeping PATH
/// injectable makes architecture selection testable without changing process
/// environment or requiring QEMU on the test host.
pub fn resolve_emulator_in_path(arch: HostArch, path: &OsStr) -> Result<PathBuf, PlatformError> {
    let directories: Vec<PathBuf> = std::env::split_paths(path).collect();
    for directory in &directories {
        let candidate = directory.join(arch.emulator_binary());
        if let Ok(metadata) = fs::metadata(&candidate) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
                    return Ok(candidate);
                }
            }
            #[cfg(not(unix))]
            if metadata.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(PlatformError::EmulatorMissing {
        arch,
        binary: arch.emulator_binary(),
        package: arch.emulator_package(),
        searched: PathBuf::from(
            directories
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(":"),
        ),
    })
}

/// Resolve the host-specific QEMU executable from PATH without assuming a
/// distribution-specific installation directory.
pub fn resolve_emulator_from_path(arch: HostArch) -> Result<PathBuf, PlatformError> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    resolve_emulator_in_path(arch, &path)
}

fn first_existing_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|path| is_readable_nonempty_file(path))
        .cloned()
}

/// Resolves the UEFI code image for `arch`, checking the distro locations in
/// order. The first existing file wins.
pub fn resolve_firmware(arch: HostArch) -> Result<PathBuf, PlatformError> {
    let searched = arch
        .firmware_candidates()
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    resolve_firmware_from_candidates(arch, searched)
}

/// Resolve firmware against explicit candidates so architecture selection can
/// be tested without relying on the host's installed UEFI packages.
pub fn resolve_firmware_from_candidates(
    arch: HostArch,
    searched: Vec<PathBuf>,
) -> Result<PathBuf, PlatformError> {
    if let Some(path) = first_existing_file(&searched) {
        return Ok(path);
    }
    Err(PlatformError::FirmwareMissing {
        arch,
        package: arch.firmware_package(),
        searched,
    })
}

/// Resolve a matching UEFI code image and writable variable-store template.
/// Never combine files from different firmware layouts.
pub fn resolve_firmware_pair(arch: HostArch) -> Result<(PathBuf, PathBuf), PlatformError> {
    let candidates = arch
        .firmware_pairs()
        .iter()
        .map(|(code, vars)| (PathBuf::from(code), PathBuf::from(vars)))
        .collect();
    resolve_firmware_pair_from_candidates(arch, candidates)
}

/// Resolve only complete firmware pairs from explicit paths.
fn is_readable_nonempty_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => fs::File::open(path).is_ok(),
        _ => false,
    }
}

pub fn resolve_firmware_pair_from_candidates(
    arch: HostArch,
    candidates: Vec<(PathBuf, PathBuf)>,
) -> Result<(PathBuf, PathBuf), PlatformError> {
    let mut searched = Vec::new();
    for (code_path, vars_path) in candidates {
        searched.push(code_path.clone());
        searched.push(vars_path.clone());
        if is_readable_nonempty_file(&code_path) && is_readable_nonempty_file(&vars_path) {
            return Ok((code_path, vars_path));
        }
    }
    Err(PlatformError::FirmwareMissing {
        arch,
        package: arch.firmware_package(),
        searched,
    })
}

/// Resolves the writable UEFI variable-store template for the selected host
/// architecture.
pub fn resolve_firmware_vars(arch: HostArch) -> Result<PathBuf, PlatformError> {
    let searched = arch
        .firmware_vars_candidates()
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    resolve_firmware_vars_from_candidates(arch, searched)
}

/// Resolve the variable-store template against explicit candidates.
pub fn resolve_firmware_vars_from_candidates(
    arch: HostArch,
    searched: Vec<PathBuf>,
) -> Result<PathBuf, PlatformError> {
    if let Some(path) = first_existing_file(&searched) {
        return Ok(path);
    }
    Err(PlatformError::FirmwareMissing {
        arch,
        package: arch.firmware_package(),
        searched,
    })
}

/// The hard KVM gate: every check must pass, and the error names each one that
/// did not. There is deliberately no software-emulation fallback here.
pub fn kvm_gate(kvm_path: &Path) -> Result<(), PlatformError> {
    let mut failed = Vec::new();

    match fs::metadata(kvm_path) {
        Ok(meta) => {
            if !meta.file_type().is_char_device() {
                failed.push(format!(
                    "{} exists but is not a character device",
                    kvm_path.display()
                ));
            }
        }
        Err(err) => failed.push(format!("{} does not exist ({err})", kvm_path.display())),
    }

    match fs::OpenOptions::new().read(true).write(true).open(kvm_path) {
        Ok(device) => {
            let api_version = unsafe { libc::ioctl(device.as_raw_fd(), 0xAE00) };
            if api_version != 12 {
                let detail = if api_version < 0 {
                    format!(" ({})", io::Error::last_os_error())
                } else {
                    String::new()
                };
                failed.push(format!(
                    "KVM_GET_API_VERSION returned {api_version}, expected 12{detail}"
                ));
            }
        }
        Err(err) => failed.push(format!(
            "{} is not readable and writable ({err})",
            kvm_path.display()
        )),
    }

    if failed.is_empty() {
        Ok(())
    } else {
        Err(PlatformError::KvmUnavailable {
            path: kvm_path.to_path_buf(),
            failed_checks: failed,
        })
    }
}

/// The qemu-img argv that makes a per-guest overlay on a read-only base image.
pub fn overlay_create_argv(base: &Path, overlay: &Path, size: Option<&str>) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "create".into(),
        "-f".into(),
        "qcow2".into(),
        "-F".into(),
        "qcow2".into(),
        "-b".into(),
        base.display().to_string(),
    ];
    argv.push(overlay.display().to_string());
    if let Some(size) = size {
        argv.push(size.to_string());
    }
    argv
}

/// Complete QEMU launch configuration. Paths are injected so unit tests do
/// not require QEMU, firmware, or KVM on the test host.
pub struct QemuConfig<'a> {
    pub arch: HostArch,
    pub emulator: &'a Path,
    pub firmware: &'a Path,
    pub firmware_vars: &'a Path,
    pub disk: &'a Path,
    pub seed: Option<&'a Path>,
    pub serial_log: &'a Path,
    pub virtio_console_log: &'a Path,
    pub memory_mib: u32,
    pub cpus: u32,
    pub ssh_host_port: Option<u16>,
    pub network_mode: &'a str,
    pub tap_interface: Option<&'a str>,
    pub qmp_socket: &'a Path,
    pub pidfile: &'a Path,
    pub name: &'a str,
}

/// Builds the full command vector used by both startup and `--dry-run`.
/// All device models are VirtIO and all accelerator flags are KVM-only.
pub fn build_qemu_argv(cfg: &QemuConfig<'_>) -> Vec<String> {
    let mut argv = vec![
        cfg.emulator.display().to_string(),
        "-no-user-config".into(),
        "-name".into(),
        cfg.name.to_string(),
        "-machine".into(),
        format!("{},accel=kvm", cfg.arch.machine_type()),
        "-drive".into(),
        format!(
            "if=pflash,format=raw,readonly=on,file={}",
            cfg.firmware.display()
        ),
        "-drive".into(),
        format!(
            "if=pflash,format=raw,readonly=off,file={}",
            cfg.firmware_vars.display()
        ),
        "-display".into(),
        "none".into(),
        "-cpu".into(),
        "host".into(),
        "-smp".into(),
        cfg.cpus.to_string(),
        "-m".into(),
        cfg.memory_mib.to_string(),
        "-drive".into(),
        format!("file={},format=qcow2,if=virtio", cfg.disk.display()),
    ];

    match cfg.network_mode {
        "none" => argv.extend(["-nic".into(), "none".into()]),
        "tap" => {
            let interface = cfg.tap_interface.expect("validated TAP interface");
            argv.extend([
                "-nic".into(),
                format!("tap,ifname={interface},script=no,downscript=no,model=virtio-net-pci"),
            ]);
        }
        _ => {
            let nic = match cfg.ssh_host_port {
                Some(port) => format!("user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{port}-:22"),
                None => "user,model=virtio-net-pci".into(),
            };
            argv.extend(["-nic".into(), nic]);
        }
    }

    argv.extend([
        "-device".into(),
        "virtio-rng-pci".into(),
        "-device".into(),
        "virtio-serial-pci".into(),
        "-chardev".into(),
        format!(
            "file,id=vectolith-console,path={},append=on",
            cfg.virtio_console_log.display()
        ),
        "-device".into(),
        "virtconsole,chardev=vectolith-console".into(),
        "-serial".into(),
        format!("file:{}", cfg.serial_log.display()),
        "-monitor".into(),
        "none".into(),
        "-boot".into(),
        "order=c".into(),
        "-rtc".into(),
        "base=utc".into(),
    ]);

    if let Some(seed) = cfg.seed {
        argv.extend([
            "-drive".into(),
            format!("file={},format=raw,if=virtio,readonly=on", seed.display()),
        ]);
    }
    argv.extend([
        "-qmp".into(),
        format!("unix:{},server=on,wait=off", cfg.qmp_socket.display()),
        "-daemonize".into(),
        "-pidfile".into(),
        cfg.pidfile.display().to_string(),
    ]);
    argv
}

/// The `--dry-run` rendering: one shell-quoted line, so what was assembled can
/// be pasted and inspected.
pub fn format_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            let shell_safe = !arg.is_empty()
                && arg.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(
                            byte,
                            b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b','
                        )
                });
            if shell_safe {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// Verifies a downloaded image against its published sha256.
/// A mismatch is an error: an image that cannot be verified is never booted.
pub fn verify_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let actual = sha256_hex(&bytes);
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch for {}: expected {expected}, got {actual}",
            path.display()
        ))
    }
}

/// A small SHA-256 so this module needs no dependency.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fake_bindir(tag: &str, binaries: &[&str]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vm-platform-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp bindir");
        for name in binaries {
            let path = dir.join(name);
            fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("fake binary");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                    .expect("make fake binary executable");
            }
        }
        dir
    }

    #[test]
    fn sha256_matches_standard_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn host_machine_name_maps_only_supported_native_architectures() {
        assert_eq!(
            HostArch::from_machine_name("x86_64"),
            Some(HostArch::X86_64)
        );
        assert_eq!(
            HostArch::from_machine_name("aarch64"),
            Some(HostArch::Aarch64)
        );
        assert_eq!(HostArch::from_machine_name("armv7l"), None);
        assert_eq!(HostArch::from_machine_name("i686"), None);
    }

    #[test]
    fn each_arch_selects_its_own_emulator() {
        let dir = fake_bindir("emu", &["qemu-system-x86_64", "qemu-system-aarch64"]);
        assert_eq!(
            resolve_emulator(HostArch::X86_64, &dir)
                .unwrap()
                .file_name()
                .unwrap(),
            "qemu-system-x86_64"
        );
        assert_eq!(
            resolve_emulator(HostArch::Aarch64, &dir)
                .unwrap()
                .file_name()
                .unwrap(),
            "qemu-system-aarch64"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn injected_path_resolves_only_the_native_architecture_binary() {
        let dir = fake_bindir(
            "path-resolution",
            &["qemu-system-x86_64", "qemu-system-aarch64"],
        );
        let path = dir.as_os_str();
        assert_eq!(
            resolve_emulator_in_path(HostArch::X86_64, path)
                .unwrap()
                .file_name()
                .unwrap(),
            "qemu-system-x86_64"
        );
        assert_eq!(
            resolve_emulator_in_path(HostArch::Aarch64, path)
                .unwrap()
                .file_name()
                .unwrap(),
            "qemu-system-aarch64"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn injected_path_rejects_non_executable_emulator_files() {
        let dir = fake_bindir("non-executable", &[]);
        let binary = dir.join("qemu-system-aarch64");
        fs::write(&binary, b"not executable").unwrap();
        let error = resolve_emulator_in_path(HostArch::Aarch64, dir.as_os_str())
            .unwrap_err()
            .to_string();
        assert!(error.contains("qemu-system-arm"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_emulator_names_its_package() {
        let dir = fake_bindir("emu-missing", &[]);
        let err = resolve_emulator(HostArch::Aarch64, &dir).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("qemu-system-arm"),
            "error should name the package: {text}"
        );
        assert!(
            text.contains("qemu-system-aarch64"),
            "error should name the binary: {text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn machine_type_is_per_arch() {
        assert_eq!(HostArch::X86_64.machine_type(), "q35");
        assert_eq!(HostArch::Aarch64.machine_type(), "virt");
    }

    #[test]
    fn firmware_resolution_rejects_empty_candidates() {
        let directory = fake_bindir("empty-firmware", &[]);
        let empty = directory.join("empty.fd");
        let valid = directory.join("valid.fd");
        fs::write(&empty, b"").unwrap();
        fs::write(&valid, b"firmware").unwrap();
        assert_eq!(first_existing_file(&[empty, valid.clone()]), Some(valid));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn firmware_resolution_selects_an_injected_existing_path() {
        let directory = fake_bindir("firmware", &[]);
        let missing = directory.join("OVMF_CODE_2M.fd");
        let existing = directory.join("OVMF_CODE_4M.fd");
        fs::write(&existing, b"test firmware").unwrap();

        assert_eq!(
            first_existing_file(&[missing, existing.clone()]),
            Some(existing)
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn firmware_pair_resolution_skips_incomplete_pairs() {
        let directory = fake_bindir("firmware-pairs", &[]);
        let code_4m = directory.join("OVMF_CODE_4M.fd");
        let vars_4m = directory.join("OVMF_VARS_4M.fd");
        let code_generic = directory.join("OVMF_CODE.fd");
        let vars_generic = directory.join("OVMF_VARS.fd");
        fs::write(&code_4m, b"code-4m").unwrap();
        fs::write(&code_generic, b"code").unwrap();
        fs::write(&vars_generic, b"vars").unwrap();

        assert_eq!(
            resolve_firmware_pair_from_candidates(
                HostArch::X86_64,
                vec![
                    (code_4m.clone(), vars_4m),
                    (code_generic.clone(), vars_generic.clone()),
                ]
            )
            .unwrap(),
            (code_generic, vars_generic)
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn firmware_pairs_never_mix_layouts() {
        for (code, vars) in HostArch::X86_64.firmware_pairs() {
            assert!(code.contains("OVMF") || code.contains("edk2"), "{code}");
            assert!(vars.contains("OVMF") || vars.contains("edk2"), "{vars}");
            assert!(
                code.contains("4M") == vars.contains("4M"),
                "{code} / {vars}"
            );
        }
        for (code, vars) in HostArch::Aarch64.firmware_pairs() {
            assert!(code.contains("AAVMF") || code.contains("edk2"), "{code}");
            assert!(vars.contains("AAVMF") || vars.contains("edk2"), "{vars}");
        }
    }

    #[test]
    fn firmware_and_variable_store_resolution_use_injected_arch_paths() {
        let directory = fake_bindir("firmware-injected", &[]);
        let arm_code = directory.join("AAVMF_CODE.fd");
        let arm_vars = directory.join("AAVMF_VARS.fd");
        fs::write(&arm_code, b"code").unwrap();
        fs::write(&arm_vars, b"vars").unwrap();

        assert_eq!(
            resolve_firmware_from_candidates(
                HostArch::Aarch64,
                vec![directory.join("missing.fd"), arm_code.clone()]
            )
            .unwrap(),
            arm_code
        );
        assert_eq!(
            resolve_firmware_vars_from_candidates(HostArch::Aarch64, vec![arm_vars.clone()])
                .unwrap(),
            arm_vars
        );

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn firmware_candidates_are_not_crossed_between_arches() {
        for path in HostArch::X86_64.firmware_candidates() {
            assert!(path.contains("OVMF") || path.contains("edk2"), "{path}");
        }
        for path in HostArch::Aarch64.firmware_candidates() {
            assert!(path.contains("AAVMF") || path.contains("edk2"), "{path}");
            assert!(
                !path.contains("OVMF"),
                "arm must never use x86 firmware: {path}"
            );
        }
        for path in HostArch::X86_64.firmware_vars_candidates() {
            assert!(path.contains("OVMF") || path.contains("edk2"), "{path}");
        }
        for path in HostArch::Aarch64.firmware_vars_candidates() {
            assert!(path.contains("AAVMF") || path.contains("edk2"), "{path}");
            assert!(
                !path.contains("OVMF"),
                "arm must never use x86 variable store: {path}"
            );
        }
    }

    #[test]
    fn missing_firmware_names_the_package_and_every_path() {
        // A nonexistent path list cannot be produced by resolve_firmware without
        // host paths, so assert on the error text it builds.
        let err = PlatformError::FirmwareMissing {
            arch: HostArch::Aarch64,
            package: HostArch::Aarch64.firmware_package(),
            searched: vec![PathBuf::from("/nonexistent/AAVMF_CODE.fd")],
        };
        let text = err.to_string();
        assert!(text.contains("qemu-efi-aarch64"), "{text}");
        assert!(text.contains("/nonexistent/AAVMF_CODE.fd"), "{text}");
    }

    #[test]
    fn kvm_gate_refuses_an_absent_device() {
        let missing = std::env::temp_dir().join(format!("no-kvm-{}", std::process::id()));
        let err = kvm_gate(&missing).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("KVM is required"), "{text}");
        assert!(text.contains("does not exist"), "{text}");
        assert!(text.contains("not readable and writable"), "{text}");
    }

    #[test]
    fn kvm_gate_checks_the_kernel_api_version_on_character_devices() {
        let error = kvm_gate(Path::new("/dev/null")).unwrap_err().to_string();
        assert!(error.contains("KVM is required"), "{error}");
        assert!(error.contains("KVM_GET_API_VERSION returned"), "{error}");
    }

    #[test]
    fn kvm_gate_refuses_a_regular_file() {
        let dir = fake_bindir("kvm-file", &["not-a-device"]);
        let path = dir.join("not-a-device");
        let err = kvm_gate(&path).unwrap_err().to_string();
        assert!(err.contains("not a character device"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlay_keeps_the_base_image_backing() {
        let argv = overlay_create_argv(
            Path::new("/var/lib/vectolith/base.qcow2"),
            Path::new("/var/lib/vectolith/guest.qcow2"),
            Some("40G"),
        );
        assert_eq!(
            argv,
            vec![
                "create",
                "-f",
                "qcow2",
                "-F",
                "qcow2",
                "-b",
                "/var/lib/vectolith/base.qcow2",
                "/var/lib/vectolith/guest.qcow2",
                "40G",
            ]
        );
    }

    #[test]
    fn dry_run_shell_quotes_all_arguments_with_metacharacters() {
        let argv = vec![
            "qemu-system-x86_64".to_owned(),
            "/run/vectolith/vm.sock".to_owned(),
            "name;touch /tmp/pwn".to_owned(),
            "quote'value".to_owned(),
            String::new(),
        ];
        let rendered = format_argv(&argv);
        assert_eq!(
            rendered,
            "qemu-system-x86_64 /run/vectolith/vm.sock 'name;touch /tmp/pwn' 'quote'\\''value' ''"
        );
    }

    #[test]
    fn argv_uses_virtio_and_never_x86_flags_on_arm() {
        let cfg = QemuConfig {
            arch: HostArch::Aarch64,
            emulator: Path::new("/usr/bin/qemu-system-aarch64"),
            firmware: Path::new("/usr/share/AAVMF/AAVMF_CODE.fd"),
            firmware_vars: Path::new("/usr/share/AAVMF/AAVMF_VARS.fd"),
            disk: Path::new("/d/guest.qcow2"),
            seed: Some(Path::new("/d/seed.iso")),
            serial_log: Path::new("/d/serial.log"),
            virtio_console_log: Path::new("/d/virtio-console.log"),
            memory_mib: 4096,
            cpus: 2,
            ssh_host_port: Some(2222),
            network_mode: "user",
            tap_interface: None,
            qmp_socket: Path::new("/d/qmp.sock"),
            pidfile: Path::new("/d/vm.pid"),
            name: "gha",
        };
        let argv = build_qemu_argv(&cfg);
        let line = format_argv(&argv);
        assert!(line.contains("-machine virt"), "{line}");
        assert!(line.contains("-cpu host"), "{line}");
        assert!(line.contains("virtio-net-pci"), "{line}");
        assert!(line.contains("format=qcow2,if=virtio"), "{line}");
        assert!(line.contains("virtio-rng-pci"), "{line}");
        assert!(line.contains("AAVMF_VARS.fd"), "{line}");
        assert!(line.contains("virtconsole"), "{line}");
        assert!(line.contains("-serial file:/d/serial.log"), "{line}");
        assert!(
            !line.contains("q35"),
            "x86 machine type leaked into arm: {line}"
        );
        assert!(!line.contains("hda"), "{line}");
    }

    #[test]
    fn argv_tap_network_uses_the_precreated_interface() {
        let cfg = QemuConfig {
            arch: HostArch::X86_64,
            emulator: Path::new("/usr/bin/qemu-system-x86_64"),
            firmware: Path::new("/usr/share/OVMF/OVMF_CODE_4M.fd"),
            firmware_vars: Path::new("/share/OVMF_VARS_4M.fd"),
            disk: Path::new("/d/guest.qcow2"),
            seed: None,
            serial_log: Path::new("/d/serial.log"),
            virtio_console_log: Path::new("/d/virtio-console.log"),
            memory_mib: 2048,
            cpus: 2,
            ssh_host_port: None,
            network_mode: "tap",
            tap_interface: Some("vmtap0"),
            qmp_socket: Path::new("/d/qmp.sock"),
            pidfile: Path::new("/d/vm.pid"),
            name: "tap-test",
        };
        let line = format_argv(&build_qemu_argv(&cfg));
        assert!(line.contains("tap,ifname=vmtap0"), "{line}");
        assert!(!line.contains("hostfwd"), "{line}");
        assert!(!line.contains("seed.iso"), "{line}");
    }

    #[test]
    fn argv_always_requires_kvm_and_host_cpu() {
        let cfg = QemuConfig {
            arch: HostArch::X86_64,
            emulator: Path::new("/usr/bin/qemu-system-x86_64"),
            firmware: Path::new("/usr/share/OVMF/OVMF_CODE_4M.fd"),
            firmware_vars: Path::new("/usr/share/OVMF/OVMF_VARS_4M.fd"),
            disk: Path::new("/d/guest.qcow2"),
            seed: Some(Path::new("/d/seed.iso")),
            serial_log: Path::new("/d/serial.log"),
            virtio_console_log: Path::new("/d/virtio-console.log"),
            memory_mib: 2048,
            cpus: 2,
            ssh_host_port: Some(2222),
            network_mode: "user",
            tap_interface: None,
            qmp_socket: Path::new("/d/qmp.sock"),
            pidfile: Path::new("/d/vm.pid"),
            name: "gha",
        };
        let line = format_argv(&build_qemu_argv(&cfg));
        assert!(line.contains("accel=kvm"), "{line}");
        assert!(!line.contains("tcg"), "{line}");
        assert!(line.contains("-cpu host"), "{line}");
        assert!(line.contains("-machine q35"), "{line}");
    }

    #[test]
    fn checksum_mismatch_is_refused() {
        let dir = fake_bindir("sha", &["image.qcow2"]);
        let image = dir.join("image.qcow2");
        let wrong = "0000000000000000000000000000000000000000000000000000000000000000";
        let err = verify_sha256(&image, wrong).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_matches_the_known_empty_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
