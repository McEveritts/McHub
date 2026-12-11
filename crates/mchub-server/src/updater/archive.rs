use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};

use crate::updater::version::expected_tar_prefix;

pub const MAX_ARCHIVE_ENTRIES: usize = 5_000;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_LONG_PATH_BYTES: usize = 4 * 1024;
const MAX_PAX_BYTES: usize = 64 * 1024;
const MAX_PATH_DEPTH: usize = 32;
const MAX_COMPONENT_BYTES: usize = 255;

const TAR_BLOCK_SIZE: usize = 512;
const COPY_BUF_SIZE: usize = 32 * 1024;
const MAX_STDERR_BYTES: usize = 4 * 1024;
const ELF_HEADER_PROBE_LEN: usize = 20;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const SIZE_LIMIT_ERROR: &str = "Release archive exceeds uncompressed size limit";

/// Returns the target-accurate `O_NOFOLLOW` open(2) flag without pulling in `libc`.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "s390x",
        target_arch = "loongarch64",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "mips",
        target_arch = "mips64",
    )
))]
pub fn open_nofollow_flag() -> i32 {
    0o400000
}

/// Returns the target-accurate `O_NOFOLLOW` open(2) flag without pulling in `libc`.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
    )
))]
pub fn open_nofollow_flag() -> i32 {
    0o100000
}

/// Returns the target-accurate `O_NOFOLLOW` open(2) flag without pulling in `libc`.
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
))]
pub fn open_nofollow_flag() -> i32 {
    0x0100
}

#[cfg(all(
    unix,
    not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "s390x",
                target_arch = "loongarch64",
                target_arch = "riscv64",
                target_arch = "riscv32",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc",
                target_arch = "powerpc64",
            )
        ),
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
    ))
))]
pub fn open_nofollow_flag() -> i32 {
    compile_error!("Unsupported unix target for O_NOFOLLOW");
}

/// Walks every prefix component of `path` (starting at `/` when absolute) and fails if any
/// existing component is a symbolic link.
pub fn ensure_no_symlink_ancestors(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("Path must not be empty");
    }

    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("Refusing symlink path component: {}", current.display());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to inspect path component {}", current.display())
                });
            }
        }
    }

    Ok(())
}

/// Verifies that `binary_path` starts with a 64-bit little-endian ELF header matching
/// `expected_arch` (`"x86_64"` or `"aarch64"`).
pub fn verify_elf_arch(binary_path: &Path, expected_arch: &str) -> Result<()> {
    let expected_machine = match expected_arch {
        "x86_64" => EM_X86_64,
        "aarch64" => EM_AARCH64,
        other => bail!("Unsupported expected ELF architecture: {other}"),
    };

    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    open_opts.custom_flags(open_nofollow_flag());

    let mut file = open_opts
        .open(binary_path)
        .with_context(|| format!("Failed to open binary {}", binary_path.display()))?;

    let mut buf = [0u8; ELF_HEADER_PROBE_LEN];
    let mut read_len = 0;
    while read_len < ELF_HEADER_PROBE_LEN {
        match file.read(&mut buf[read_len..]) {
            Ok(0) => break,
            Ok(n) => read_len += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to read ELF header from {}", binary_path.display())
                });
            }
        }
    }

    if read_len != ELF_HEADER_PROBE_LEN {
        bail!(
            "Binary {} is too small to contain an ELF header ({read_len} bytes, expected {ELF_HEADER_PROBE_LEN})",
            binary_path.display()
        );
    }

    if &buf[0..4] != b"\x7fELF" {
        bail!(
            "Binary {} does not have ELF magic bytes",
            binary_path.display()
        );
    }
    if buf[4] != 2 {
        bail!(
            "Binary {} is not a 64-bit ELF binary (EI_CLASS={})",
            binary_path.display(),
            buf[4]
        );
    }
    if buf[5] != 1 {
        bail!(
            "Binary {} is not a little-endian ELF binary (EI_DATA={})",
            binary_path.display(),
            buf[5]
        );
    }

    let e_machine = u16::from_le_bytes([buf[18], buf[19]]);
    if e_machine != expected_machine {
        bail!(
            "Binary {} ELF architecture mismatch: found e_machine={e_machine}, expected {expected_arch} ({expected_machine})",
            binary_path.display()
        );
    }

    Ok(())
}

/// Strictly extracts a verified release `.tar.gz` into an existing empty directory without
/// following symlinks or accepting special tar entry types.
#[cfg(not(unix))]
pub fn extract_release_tarball(
    _tarball_path: &Path,
    _dest_dir: &Path,
    _tag: &str,
    _expected_arch: &str,
) -> Result<()> {
    bail!("Release archive extraction is only supported on Unix targets")
}

/// Strictly extracts a verified release `.tar.gz` into an existing empty directory without
/// following symlinks or accepting special tar entry types.
#[cfg(unix)]
pub fn extract_release_tarball(
    tarball_path: &Path,
    dest_dir: &Path,
    tag: &str,
    expected_arch: &str,
) -> Result<()> {
    let tarball_meta = fs::symlink_metadata(tarball_path)
        .with_context(|| format!("Failed to stat release tarball {}", tarball_path.display()))?;
    if tarball_meta.file_type().is_symlink() || !tarball_meta.file_type().is_file() {
        bail!(
            "Release tarball must be a regular file (not a symlink): {}",
            tarball_path.display()
        );
    }

    let dest_meta = fs::symlink_metadata(dest_dir)
        .with_context(|| format!("Failed to stat extraction directory {}", dest_dir.display()))?;
    if dest_meta.file_type().is_symlink() || !dest_meta.file_type().is_dir() {
        bail!(
            "Extraction destination must be a real directory (not a symlink): {}",
            dest_dir.display()
        );
    }
    ensure_no_symlink_ancestors(dest_dir)?;

    let mut existing = fs::read_dir(dest_dir)
        .with_context(|| format!("Failed to read extraction directory {}", dest_dir.display()))?;
    if let Some(entry) = existing.next() {
        let entry = entry.with_context(|| {
            format!(
                "Failed to inspect extraction directory {}",
                dest_dir.display()
            )
        })?;
        bail!(
            "Extraction destination {} must be empty (found '{}')",
            dest_dir.display(),
            entry.file_name().to_string_lossy()
        );
    }
    drop(existing);

    let raw_prefix = expected_tar_prefix(tag, expected_arch);
    let bare_prefix = raw_prefix.trim_end_matches('/');
    if bare_prefix.is_empty() {
        bail!("Expected release archive prefix must not be empty");
    }
    let slash_prefix = format!("{bare_prefix}/");

    let gzip_bin = if Path::new("/usr/bin/gzip").exists() {
        "/usr/bin/gzip"
    } else {
        "gzip"
    };

    let mut child = Command::new(gzip_bin)
        .args(["-dc", "--"])
        .arg(tarball_path)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to spawn gzip binary '{gzip_bin}'"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Failed to capture gzip stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Failed to capture gzip stderr pipe"))?;

    // Drop order on early exit: reader -> child_guard (kills & reaps gzip) -> stderr_collector (joins).
    let stderr_collector = StderrCollector::spawn(stderr);
    let child_guard = ChildGuard::new(child);
    let mut reader = LimitedReader::new(stdout, MAX_UNCOMPRESSED_BYTES);

    extract_tar_stream(&mut reader, dest_dir, &slash_prefix, bare_prefix)?;
    drop(reader);

    let status = child_guard
        .wait()
        .context("Failed to wait for gzip decompression process")?;
    let stderr_bytes = stderr_collector.finish();
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let snippet = stderr_text.trim();
        if snippet.is_empty() {
            bail!("gzip decompression failed with status {status}");
        }
        bail!("gzip decompression failed with status {status}: {snippet}");
    }

    verify_extracted_layout(dest_dir, expected_arch)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    RegularFile,
}

#[derive(Default)]
struct PaxOverrides {
    path: Option<String>,
    size: Option<u64>,
}

#[derive(Default)]
struct ParsedPax {
    path: Option<Option<String>>,
    size: Option<Option<u64>>,
}

impl ParsedPax {
    fn apply_into(self, target: &mut PaxOverrides) {
        if let Some(path) = self.path {
            target.path = path;
        }
        if let Some(size) = self.size {
            target.size = size;
        }
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn wait(mut self) -> io::Result<ExitStatus> {
        if let Some(mut child) = self.child.take() {
            match child.wait() {
                Ok(status) => Ok(status),
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(err)
                }
            }
        } else {
            Err(io::Error::other("gzip child process already reaped"))
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct StderrCollector {
    handle: Option<JoinHandle<Vec<u8>>>,
}

impl StderrCollector {
    fn spawn(mut stderr: ChildStderr) -> Self {
        let handle = thread::spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = MAX_STDERR_BYTES.saturating_sub(captured.len());
                        if room > 0 {
                            captured.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            captured
        });
        Self {
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.handle
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for StderrCollector {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct LimitedReader<R> {
    inner: R,
    bytes_read: u64,
    limit: u64,
    limit_exceeded: bool,
}

impl<R> LimitedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            bytes_read: 0,
            limit,
            limit_exceeded: false,
        }
    }

    fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.bytes_read)
    }

    fn limit_exceeded(&self) -> bool {
        self.limit_exceeded
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.limit_exceeded {
            return Err(io::Error::new(io::ErrorKind::InvalidData, SIZE_LIMIT_ERROR));
        }
        if buf.is_empty() {
            return Ok(0);
        }

        let remaining = self.remaining();
        if remaining == 0 {
            let mut probe = [0u8; 1];
            let n = self.inner.read(&mut probe)?;
            if n > 0 {
                self.limit_exceeded = true;
                return Err(io::Error::new(io::ErrorKind::InvalidData, SIZE_LIMIT_ERROR));
            }
            return Ok(0);
        }

        let allowed = remaining.saturating_add(1).min(buf.len() as u64) as usize;
        let n = self.inner.read(&mut buf[..allowed])?;
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        if self.bytes_read > self.limit {
            self.limit_exceeded = true;
            return Err(io::Error::new(io::ErrorKind::InvalidData, SIZE_LIMIT_ERROR));
        }
        Ok(n)
    }
}

#[cfg(unix)]
fn extract_tar_stream<R: Read>(
    reader: &mut LimitedReader<R>,
    dest_dir: &Path,
    slash_prefix: &str,
    bare_prefix: &str,
) -> Result<()> {
    let mut global_pax = PaxOverrides::default();
    let mut pending_pax: Option<PaxOverrides> = None;
    let mut pending_gnu_longname: Option<String> = None;
    let mut seen_paths = HashSet::new();
    let mut entry_count: usize = 0;
    let mut metadata_count: usize = 0;
    let max_metadata_headers = MAX_ARCHIVE_ENTRIES.saturating_mul(2);
    let mut copy_buf = vec![0u8; COPY_BUF_SIZE];

    loop {
        let Some(header) = read_block(reader)? else {
            ensure_no_pending_metadata(&pending_pax, &pending_gnu_longname)?;
            bail!("Unexpected EOF in release archive (missing end-of-archive zero blocks)");
        };

        if is_zero_block(&header) {
            let Some(second) = read_block(reader)? else {
                ensure_no_pending_metadata(&pending_pax, &pending_gnu_longname)?;
                bail!("Unexpected EOF after single zero block in release archive");
            };
            if !is_zero_block(&second) {
                bail!("Unexpected non-zero block following end-of-archive zero block");
            }
            ensure_no_pending_metadata(&pending_pax, &pending_gnu_longname)?;
            drain_trailing_zeros(reader, &mut copy_buf)?;
            return Ok(());
        }

        verify_tar_checksum(&header)?;
        let header_size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];

        match typeflag {
            b'x' => {
                metadata_count += 1;
                if metadata_count > max_metadata_headers {
                    bail!("Release archive exceeds maximum extended header count");
                }
                if pending_pax.is_some() {
                    bail!("Duplicate consecutive PAX extended header ('x') in release archive");
                }
                let payload = read_metadata_payload(
                    reader,
                    header_size,
                    MAX_PAX_BYTES,
                    "PAX extended header",
                )?;
                let parsed = parse_pax_records(&payload, false)?;
                let mut overrides = PaxOverrides::default();
                parsed.apply_into(&mut overrides);
                pending_pax = Some(overrides);
                continue;
            }
            b'g' => {
                metadata_count += 1;
                if metadata_count > max_metadata_headers {
                    bail!("Release archive exceeds maximum extended header count");
                }
                ensure_no_pending_metadata(&pending_pax, &pending_gnu_longname)?;
                let payload =
                    read_metadata_payload(reader, header_size, MAX_PAX_BYTES, "PAX global header")?;
                let parsed = parse_pax_records(&payload, true)?;
                parsed.apply_into(&mut global_pax);
                continue;
            }
            b'L' => {
                metadata_count += 1;
                if metadata_count > max_metadata_headers {
                    bail!("Release archive exceeds maximum extended header count");
                }
                if pending_gnu_longname.is_some() {
                    bail!("Duplicate consecutive GNU LongName header ('L') in release archive");
                }
                let mut payload = read_metadata_payload(
                    reader,
                    header_size,
                    MAX_LONG_PATH_BYTES,
                    "GNU LongName header",
                )?;
                while payload.last() == Some(&0) {
                    payload.pop();
                }
                if payload.is_empty() {
                    bail!("GNU LongName header in release archive is empty");
                }
                let long_name =
                    String::from_utf8(payload).context("GNU LongName header is not valid UTF-8")?;
                pending_gnu_longname = Some(long_name);
                continue;
            }
            _ => {}
        }

        let entry_pax = pending_pax.take();
        let entry_longname = pending_gnu_longname.take();
        let override_path = entry_pax
            .as_ref()
            .and_then(|p| p.path.clone())
            .or(entry_longname)
            .or_else(|| global_pax.path.clone());

        let kind = match typeflag {
            b'5' => EntryKind::Directory,
            b'0' | 0 => EntryKind::RegularFile,
            other => {
                let display_path = override_path.unwrap_or_else(|| {
                    String::from_utf8_lossy(&header_raw_path_bytes(&header)).into_owned()
                });
                let kind_label = describe_typeflag(other);
                let flag_display = if other.is_ascii_graphic() {
                    format!("'{}' (0x{other:02x})", other as char)
                } else {
                    format!("0x{other:02x}")
                };
                bail!(
                    "Rejected tar {kind_label} entry (typeflag {flag_display}) at path '{display_path}'"
                );
            }
        };

        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            bail!("Release archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})");
        }

        let raw_path = match override_path {
            Some(path) => path,
            None => extract_header_path(&header)?,
        };
        let effective_size = entry_pax
            .and_then(|p| p.size)
            .or(global_pax.size)
            .unwrap_or(header_size);

        if kind == EntryKind::Directory && effective_size != 0 {
            bail!("Directory entry '{raw_path}' has non-zero size ({effective_size})");
        }
        if effective_size > reader.remaining() {
            bail!(SIZE_LIMIT_ERROR);
        }

        let Some(segments) = normalize_entry_path(&raw_path, slash_prefix, bare_prefix, kind)?
        else {
            if !seen_paths.insert(String::new()) {
                bail!("Duplicate archive root directory entry: '{raw_path}'");
            }
            continue;
        };

        let normalized = segments.join("/");
        if !seen_paths.insert(normalized.clone()) {
            bail!("Duplicate archive entry path: '{normalized}'");
        }

        match kind {
            EntryKind::Directory => {
                ensure_dir_components(dest_dir, &segments)?;
            }
            EntryKind::RegularFile => {
                let Some((file_name, parent_segments)) = segments.split_last() else {
                    bail!("Archive regular file entry has empty relative path: '{raw_path}'");
                };
                let parent_dir = ensure_dir_components(dest_dir, parent_segments)?;
                let file_path = parent_dir.join(file_name);
                let mode = if normalized == "mchub-server" {
                    0o755
                } else {
                    0o644
                };

                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .custom_flags(open_nofollow_flag())
                    .open(&file_path)
                    .with_context(|| {
                        format!("Failed to create extracted file {}", file_path.display())
                    })?;

                let mut remaining = effective_size;
                while remaining > 0 {
                    let to_read = remaining.min(copy_buf.len() as u64) as usize;
                    match reader.read(&mut copy_buf[..to_read]) {
                        Ok(0) => {
                            bail!("Unexpected EOF while reading archive file '{normalized}'");
                        }
                        Ok(n) => {
                            file.write_all(&copy_buf[..n]).with_context(|| {
                                format!("Failed writing extracted file '{normalized}'")
                            })?;
                            remaining -= n as u64;
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => {
                            if reader.limit_exceeded() {
                                bail!(SIZE_LIMIT_ERROR);
                            }
                            return Err(err).with_context(|| {
                                format!("Failed reading archive file '{normalized}'")
                            });
                        }
                    }
                }

                if normalized == "mchub-server" {
                    file.sync_all()
                        .context("Failed to sync extracted mchub-server binary")?;
                } else {
                    file.flush().with_context(|| {
                        format!("Failed to flush extracted file '{normalized}'")
                    })?;
                }

                file.set_permissions(fs::Permissions::from_mode(mode))
                    .with_context(|| {
                        format!("Failed to set permissions on extracted file '{normalized}'")
                    })?;
                drop(file);

                discard_padding(reader, effective_size)?;
            }
        }
    }
}

fn ensure_no_pending_metadata(
    pending_pax: &Option<PaxOverrides>,
    pending_gnu_longname: &Option<String>,
) -> Result<()> {
    if pending_pax.is_some() || pending_gnu_longname.is_some() {
        bail!("Dangling extended tar header without a following target entry");
    }
    Ok(())
}

fn is_zero_block(block: &[u8; TAR_BLOCK_SIZE]) -> bool {
    block.iter().all(|&b| b == 0)
}

fn read_block<R: Read>(reader: &mut LimitedReader<R>) -> Result<Option<[u8; TAR_BLOCK_SIZE]>> {
    let mut block = [0u8; TAR_BLOCK_SIZE];
    let mut offset = 0;
    while offset < TAR_BLOCK_SIZE {
        match reader.read(&mut block[offset..]) {
            Ok(0) => {
                if offset == 0 {
                    return Ok(None);
                }
                bail!(
                    "Truncated tar block in release archive ({offset} of {TAR_BLOCK_SIZE} bytes)"
                );
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                if reader.limit_exceeded() {
                    bail!(SIZE_LIMIT_ERROR);
                }
                return Err(err).context("Failed reading release archive stream");
            }
        }
    }
    Ok(Some(block))
}

fn read_exact_limited<R: Read>(
    reader: &mut LimitedReader<R>,
    buf: &mut [u8],
    label: &str,
) -> Result<()> {
    let mut offset = 0;
    while offset < buf.len() {
        match reader.read(&mut buf[offset..]) {
            Ok(0) => bail!("Unexpected EOF while reading {label} in release archive"),
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                if reader.limit_exceeded() {
                    bail!(SIZE_LIMIT_ERROR);
                }
                return Err(err).with_context(|| format!("Failed while reading {label}"));
            }
        }
    }
    Ok(())
}

fn discard_padding<R: Read>(reader: &mut LimitedReader<R>, entry_size: u64) -> Result<()> {
    let rem = (entry_size % TAR_BLOCK_SIZE as u64) as usize;
    if rem == 0 {
        return Ok(());
    }
    let pad_len = TAR_BLOCK_SIZE - rem;
    let mut pad = [0u8; TAR_BLOCK_SIZE];
    read_exact_limited(reader, &mut pad[..pad_len], "tar alignment padding")
}

fn drain_trailing_zeros<R: Read>(reader: &mut LimitedReader<R>, buf: &mut [u8]) -> Result<()> {
    loop {
        match reader.read(buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if buf[..n].iter().any(|&b| b != 0) {
                    bail!("Unexpected non-zero trailing data after tar end-of-archive marker");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                if reader.limit_exceeded() {
                    bail!(SIZE_LIMIT_ERROR);
                }
                return Err(err).context("Failed while draining trailing tar archive bytes");
            }
        }
    }
}

fn read_metadata_payload<R: Read>(
    reader: &mut LimitedReader<R>,
    size: u64,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if size > max_bytes as u64 {
        bail!("{label} exceeds maximum allowed size ({size} > {max_bytes} bytes)");
    }
    if size > reader.remaining() {
        bail!(SIZE_LIMIT_ERROR);
    }
    let len = usize::try_from(size).context("Metadata header size conversion overflow")?;
    let mut payload = vec![0u8; len];
    read_exact_limited(reader, &mut payload, label)?;
    discard_padding(reader, size)?;
    Ok(payload)
}

fn verify_tar_checksum(header: &[u8; TAR_BLOCK_SIZE]) -> Result<()> {
    let expected =
        parse_octal_u64(&header[148..156], false).context("Invalid tar header checksum field")?;

    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (idx, &raw) in header.iter().enumerate() {
        let byte = if (148..156).contains(&idx) { b' ' } else { raw };
        unsigned_sum += u64::from(byte);
        signed_sum += i64::from(byte as i8);
    }

    let matches_unsigned = expected == unsigned_sum;
    let matches_signed = signed_sum >= 0 && expected == signed_sum as u64;
    if !matches_unsigned && !matches_signed {
        bail!("Tar header checksum mismatch (header={expected}, computed={unsigned_sum})");
    }
    Ok(())
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
    let Some(&first) = field.first() else {
        bail!("Empty tar size field");
    };
    if first & 0x80 != 0 {
        if first & 0x40 != 0 {
            bail!("Negative binary size in tar header");
        }
        let mut value = u64::from(first & 0x3f);
        for &byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(byte)))
                .ok_or_else(|| anyhow!("Binary size overflow in tar header"))?;
        }
        return Ok(value);
    }
    parse_octal_u64(field, true).context("Invalid tar header size field")
}

fn parse_octal_u64(field: &[u8], allow_empty: bool) -> Result<u64> {
    let before_nul = match field.iter().position(|&b| b == 0) {
        Some(pos) => {
            if field[pos + 1..].iter().any(|&b| b != 0 && b != b' ') {
                bail!("Unexpected trailing data after NUL in tar octal field");
            }
            &field[..pos]
        }
        None => field,
    };

    let trimmed_start = before_nul
        .iter()
        .position(|&b| b != b' ')
        .map_or(&[][..], |idx| &before_nul[idx..]);
    let trimmed = trimmed_start
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(&[][..], |idx| &trimmed_start[..=idx]);

    if trimmed.is_empty() {
        if allow_empty {
            return Ok(0);
        }
        bail!("Empty tar octal field");
    }

    let mut value: u64 = 0;
    for &byte in trimmed {
        if !(b'0'..=b'7').contains(&byte) {
            bail!("Invalid octal digit 0x{byte:02x} in tar header field");
        }
        value = value
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(byte - b'0')))
            .ok_or_else(|| anyhow!("Octal field overflow in tar header"))?;
    }
    Ok(value)
}

fn read_cstr_bytes(field: &[u8]) -> &[u8] {
    match field.iter().position(|&b| b == 0) {
        Some(pos) => &field[..pos],
        None => field,
    }
}

fn header_raw_path_bytes(header: &[u8; TAR_BLOCK_SIZE]) -> Vec<u8> {
    let name = read_cstr_bytes(&header[0..100]);
    let prefix = if header[257..263].starts_with(b"ustar") {
        read_cstr_bytes(&header[345..500])
    } else {
        &[]
    };
    if prefix.is_empty() {
        name.to_vec()
    } else {
        let mut combined = Vec::with_capacity(prefix.len() + 1 + name.len());
        combined.extend_from_slice(prefix);
        combined.push(b'/');
        combined.extend_from_slice(name);
        combined
    }
}

fn extract_header_path(header: &[u8; TAR_BLOCK_SIZE]) -> Result<String> {
    String::from_utf8(header_raw_path_bytes(header)).context("Tar header path is not valid UTF-8")
}

fn parse_pax_records(data: &[u8], is_global: bool) -> Result<ParsedPax> {
    let mut parsed = ParsedPax::default();
    let mut pos = 0;

    while pos < data.len() {
        let rest = &data[pos..];
        let Some(space_rel) = rest.iter().position(|&b| b == b' ') else {
            bail!("Malformed PAX record: missing length delimiter");
        };
        let len_bytes = &rest[..space_rel];
        if len_bytes.is_empty()
            || !len_bytes.iter().all(u8::is_ascii_digit)
            || (len_bytes.len() > 1 && len_bytes[0] == b'0')
        {
            bail!("Malformed PAX record: invalid byte length field");
        }
        let len_str = std::str::from_utf8(len_bytes)
            .context("Malformed PAX record: non-UTF-8 length field")?;
        let record_len = len_str
            .parse::<usize>()
            .context("Malformed PAX record: length overflow")?;
        if record_len <= space_rel + 1 {
            bail!("Malformed PAX record: declared length is too short");
        }
        let record_end = pos
            .checked_add(record_len)
            .ok_or_else(|| anyhow!("Malformed PAX record: offset overflow"))?;
        if record_end > data.len() {
            bail!("Malformed PAX record: declared length exceeds payload");
        }
        if data[record_end - 1] != b'\n' {
            bail!("Malformed PAX record: missing trailing newline");
        }

        let body = &data[pos + space_rel + 1..record_end - 1];
        let Some(eq_rel) = body.iter().position(|&b| b == b'=') else {
            bail!("Malformed PAX record: missing '=' separator");
        };
        let key_bytes = &body[..eq_rel];
        let val_bytes = &body[eq_rel + 1..];
        if key_bytes.is_empty() || key_bytes.contains(&0) {
            bail!("Malformed PAX record: invalid keyword");
        }
        let key = std::str::from_utf8(key_bytes)
            .context("Malformed PAX record: keyword is not valid UTF-8")?;

        match key {
            "path" => {
                if is_global && val_bytes.is_empty() {
                    parsed.path = Some(None);
                } else {
                    if val_bytes.len() > MAX_LONG_PATH_BYTES {
                        bail!(
                            "PAX path exceeds maximum length ({} > {MAX_LONG_PATH_BYTES} bytes)",
                            val_bytes.len()
                        );
                    }
                    if val_bytes.contains(&0) {
                        bail!("PAX path contains NUL byte");
                    }
                    let path =
                        std::str::from_utf8(val_bytes).context("PAX path is not valid UTF-8")?;
                    parsed.path = Some(Some(path.to_owned()));
                }
            }
            "size" => {
                if is_global && val_bytes.is_empty() {
                    parsed.size = Some(None);
                } else {
                    if val_bytes.is_empty() || !val_bytes.iter().all(u8::is_ascii_digit) {
                        bail!("PAX size must be a base-10 non-negative integer");
                    }
                    let size_str =
                        std::str::from_utf8(val_bytes).context("PAX size is not valid UTF-8")?;
                    let size = size_str.parse::<u64>().context("PAX size overflows u64")?;
                    parsed.size = Some(Some(size));
                }
            }
            _ => {}
        }

        pos = record_end;
    }

    Ok(parsed)
}

fn describe_typeflag(typeflag: u8) -> &'static str {
    match typeflag {
        b'1' => "hardlink",
        b'2' => "symlink",
        b'3' => "character device",
        b'4' => "block device",
        b'6' => "FIFO",
        b'7' => "contiguous file",
        b'K' => "GNU longlink",
        b'S' => "GNU sparse file",
        b'D' => "GNU dumpdir",
        b'M' => "GNU multivolume",
        b'V' => "GNU volume header",
        _ => "unknown",
    }
}

fn normalize_entry_path(
    raw_path: &str,
    slash_prefix: &str,
    bare_prefix: &str,
    kind: EntryKind,
) -> Result<Option<Vec<String>>> {
    if raw_path.is_empty() {
        bail!("Archive entry has an empty path");
    }
    if raw_path.len() > MAX_LONG_PATH_BYTES {
        bail!("Archive entry path exceeds maximum length ({MAX_LONG_PATH_BYTES} bytes)");
    }
    if raw_path.contains('\0') {
        bail!("Archive entry path contains NUL byte");
    }
    if raw_path.contains('\\') {
        bail!("Archive entry path contains forbidden backslash: '{raw_path}'");
    }
    if raw_path.bytes().any(|b| b.is_ascii_control()) {
        bail!("Archive entry path contains forbidden ASCII control character");
    }

    let mut stripped = raw_path;
    while let Some(rest) = stripped.strip_prefix("./") {
        stripped = rest;
    }

    if stripped == bare_prefix {
        return match kind {
            EntryKind::Directory => Ok(None),
            EntryKind::RegularFile => {
                bail!("Archive regular file entry matches root prefix directory: '{raw_path}'")
            }
        };
    }

    let Some(mut rel) = stripped.strip_prefix(slash_prefix) else {
        if stripped.starts_with('/') {
            bail!("Archive entry uses forbidden absolute path: '{raw_path}'");
        }
        if stripped.split('/').any(|seg| seg == "..") {
            bail!("Archive entry uses forbidden path traversal: '{raw_path}'");
        }
        bail!("Archive entry '{raw_path}' does not start with expected prefix '{slash_prefix}'");
    };

    match kind {
        EntryKind::Directory => {
            if rel.is_empty() {
                return Ok(None);
            }
            if let Some(trimmed) = rel.strip_suffix('/') {
                rel = trimmed;
            }
            if rel.is_empty() {
                bail!("Archive directory entry contains empty path segment: '{raw_path}'");
            }
        }
        EntryKind::RegularFile => {
            if rel.is_empty() {
                bail!("Archive regular file entry has empty relative path: '{raw_path}'");
            }
            if rel.ends_with('/') {
                bail!("Archive regular file entry must not end with '/': '{raw_path}'");
            }
        }
    }

    let mut segments = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() {
            bail!("Archive entry path contains empty segment: '{raw_path}'");
        }
        if seg.len() > MAX_COMPONENT_BYTES {
            bail!(
                "Archive entry path component exceeds {MAX_COMPONENT_BYTES} bytes in '{raw_path}'"
            );
        }
        if seg == "." || seg == ".." {
            bail!("Archive entry path contains forbidden segment '{seg}': '{raw_path}'");
        }
        segments.push(seg.to_owned());
        if segments.len() > MAX_PATH_DEPTH {
            bail!("Archive entry path exceeds maximum depth ({MAX_PATH_DEPTH}): '{raw_path}'");
        }
    }

    Ok(Some(segments))
}

#[cfg(unix)]
fn ensure_dir_components(dest_dir: &Path, components: &[String]) -> Result<PathBuf> {
    let mut current = dest_dir.to_path_buf();
    for component in components {
        current.push(component);
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o755);
        match builder.create(&current) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&current).with_context(|| {
                    format!("Failed to stat created directory {}", current.display())
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    bail!(
                        "Created archive path component is not a real directory: {}",
                        current.display()
                    );
                }
                if (meta.permissions().mode() & 0o7777) != 0o755 {
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o755)).with_context(
                        || format!("Failed to set mode 0755 on directory {}", current.display()),
                    )?;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&current).with_context(|| {
                    format!("Failed to stat existing directory {}", current.display())
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    bail!(
                        "Existing archive path component is not a real directory: {}",
                        current.display()
                    );
                }
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to create extracted directory {}", current.display())
                });
            }
        }
    }
    Ok(current)
}

#[cfg(unix)]
fn verify_extracted_layout(dest_dir: &Path, expected_arch: &str) -> Result<()> {
    let bin_path = dest_dir.join("mchub-server");
    let bin_meta = fs::symlink_metadata(&bin_path)
        .context("Extracted release archive is missing mchub-server")?;
    if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_file() {
        bail!("Extracted mchub-server is not a regular file");
    }
    if bin_meta.len() == 0 {
        bail!("Extracted mchub-server binary is empty");
    }
    verify_elf_arch(&bin_path, expected_arch)?;

    let dist_dir = dest_dir.join("dist");
    let dist_meta =
        fs::symlink_metadata(&dist_dir).context("Extracted release archive is missing dist/")?;
    if dist_meta.file_type().is_symlink() || !dist_meta.file_type().is_dir() {
        bail!("Extracted dist path is not a real directory");
    }

    let index_path = dist_dir.join("index.html");
    let index_meta = fs::symlink_metadata(&index_path)
        .context("Extracted release archive is missing dist/index.html")?;
    if index_meta.file_type().is_symlink() || !index_meta.file_type().is_file() {
        bail!("Extracted dist/index.html is not a regular file");
    }
    if index_meta.len() == 0 {
        bail!("Extracted dist/index.html is empty");
    }

    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::TempDir;

    const TEST_TAG: &str = "v0.1.8";
    const TEST_ARCH: &str = "x86_64";
    const TEST_PREFIX: &str = "mchub-v0.1.8-linux-x86_64/";

    fn temp_workspace() -> (TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let dest = base.join("dest");
        fs::create_dir(&dest).unwrap();
        (dir, base, dest)
    }

    fn minimal_elf64(e_machine: u16) -> Vec<u8> {
        let mut elf = vec![0u8; 64];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELFCLASS64
        elf[5] = 1; // ELFDATA2LSB
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        elf
    }

    fn write_octal(slot: &mut [u8], value: u64) {
        let width = slot.len() - 1;
        let formatted = format!("{value:0width$o}\0");
        assert_eq!(formatted.len(), slot.len());
        slot.copy_from_slice(formatted.as_bytes());
    }

    fn build_ustar_header(
        name: &str,
        typeflag: u8,
        mode: u32,
        size: u64,
        linkname: &str,
    ) -> [u8; TAR_BLOCK_SIZE] {
        assert!(
            name.len() <= 100,
            "test header name exceeds 100 bytes: {name}"
        );
        assert!(linkname.len() <= 100, "test linkname exceeds 100 bytes");

        let mut header = [0u8; TAR_BLOCK_SIZE];
        header[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut header[100..108], u64::from(mode));
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], size);
        write_octal(&mut header[136..148], 0);
        header[148..156].fill(b' ');
        header[156] = typeflag;
        header[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");

        let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
        let formatted = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(formatted.as_bytes());
        header
    }

    fn push_tar_entry(
        tar: &mut Vec<u8>,
        name: &str,
        typeflag: u8,
        mode: u32,
        payload: &[u8],
        linkname: &str,
    ) {
        let header = build_ustar_header(name, typeflag, mode, payload.len() as u64, linkname);
        tar.extend_from_slice(&header);
        tar.extend_from_slice(payload);
        let rem = payload.len() % TAR_BLOCK_SIZE;
        if rem != 0 {
            tar.resize(tar.len() + (TAR_BLOCK_SIZE - rem), 0);
        }
    }

    fn build_pax_record(key: &str, value: &str) -> Vec<u8> {
        let suffix = format!(" {key}={value}\n");
        let mut total = suffix.len() + 1;
        loop {
            let line = format!("{total}{suffix}");
            if line.len() == total {
                return line.into_bytes();
            }
            total = line.len();
        }
    }

    fn push_pax_file(tar: &mut Vec<u8>, full_path: &str, mode: u32, payload: &[u8]) {
        let mut pax = build_pax_record("path", full_path);
        pax.extend_from_slice(&build_pax_record("size", &payload.len().to_string()));
        push_tar_entry(tar, "PaxHeader/entry", b'x', 0o644, &pax, "");
        push_tar_entry(tar, "PaxHeader/placeholder", b'0', mode, payload, "");
    }

    fn base_valid_tar(prefix: &str, e_machine: u16) -> Vec<u8> {
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, prefix, b'5', 0o755, &[], "");
        push_tar_entry(
            &mut tar,
            &format!("{prefix}mchub-server"),
            b'0',
            0o600,
            &minimal_elf64(e_machine),
            "",
        );
        push_tar_entry(&mut tar, &format!("{prefix}dist/"), b'5', 0o700, &[], "");
        push_tar_entry(
            &mut tar,
            &format!("{prefix}dist/index.html"),
            b'0',
            0o777,
            b"<!doctype html><title>McHub</title>",
            "",
        );
        tar
    }

    fn write_gzipped_tar(path: &Path, mut tar: Vec<u8>) {
        tar.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        let out_file = File::create(path).unwrap();
        let mut child = Command::new("gzip")
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&tar).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "gzip failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn extracts_valid_x86_64_archive_with_modes_and_pax_long_name() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("release.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        let long_rel = format!("dist/assets/{}.wasm", "a".repeat(110));
        let long_full = format!("{TEST_PREFIX}{long_rel}");
        assert!(long_full.len() > 100);
        push_pax_file(&mut tar, &long_full, 0o755, b"wasm-bytes");
        write_gzipped_tar(&tarball, tar);

        extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap();

        let bin_meta = fs::symlink_metadata(dest.join("mchub-server")).unwrap();
        assert_eq!(bin_meta.permissions().mode() & 0o7777, 0o755);

        let index_meta = fs::symlink_metadata(dest.join("dist/index.html")).unwrap();
        assert_eq!(index_meta.permissions().mode() & 0o7777, 0o644);
        assert_eq!(
            fs::read(dest.join("dist/index.html")).unwrap(),
            b"<!doctype html><title>McHub</title>"
        );

        let long_path = dest.join(&long_rel);
        let long_meta = fs::symlink_metadata(&long_path).unwrap();
        assert_eq!(long_meta.permissions().mode() & 0o7777, 0o644);
        assert_eq!(fs::read(&long_path).unwrap(), b"wasm-bytes");
    }

    #[test]
    fn rejects_parent_dir_traversal() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("traversal.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        push_tar_entry(
            &mut tar,
            &format!("{TEST_PREFIX}dist/../../escape.txt"),
            b'0',
            0o644,
            b"nope",
            "",
        );
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(err.to_string().contains(".."), "unexpected error: {err}");
    }

    #[test]
    fn rejects_absolute_path() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("absolute.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        push_tar_entry(&mut tar, "/etc/passwd", b'0', 0o644, b"nope", "");
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("absolute"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_symlink_entry() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("symlink.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        push_tar_entry(
            &mut tar,
            &format!("{TEST_PREFIX}dist/link"),
            b'2',
            0o777,
            &[],
            "/etc/passwd",
        );
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_hardlink_entry() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("hardlink.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        push_tar_entry(
            &mut tar,
            &format!("{TEST_PREFIX}dist/hardlink"),
            b'1',
            0o644,
            &[],
            &format!("{TEST_PREFIX}mchub-server"),
        );
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("hardlink"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_wrong_top_level_prefix() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("wrong-prefix.tar.gz");
        let tar = base_valid_tar("mchub-v9.9.9-linux-x86_64/", EM_X86_64);
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("expected prefix"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_duplicate_regular_file_path() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("duplicate.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        push_tar_entry(
            &mut tar,
            &format!("{TEST_PREFIX}dist/index.html"),
            b'0',
            0o644,
            b"duplicate",
            "",
        );
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("Duplicate"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_wrong_elf_arch() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("wrong-arch.tar.gz");
        let tar = base_valid_tar(TEST_PREFIX, EM_AARCH64);
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("architecture mismatch"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_missing_dist_index_html() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("missing-index.tar.gz");
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, TEST_PREFIX, b'5', 0o755, &[], "");
        push_tar_entry(
            &mut tar,
            &format!("{TEST_PREFIX}mchub-server"),
            b'0',
            0o755,
            &minimal_elf64(EM_X86_64),
            "",
        );
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("missing dist"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_backslash_in_entry_path() {
        let (_dir, base, dest) = temp_workspace();
        let tarball = base.join("backslash.tar.gz");
        let mut tar = base_valid_tar(TEST_PREFIX, EM_X86_64);
        push_tar_entry(
            &mut tar,
            &format!("{TEST_PREFIX}dist\\evil.html"),
            b'0',
            0o644,
            b"nope",
            "",
        );
        write_gzipped_tar(&tarball, tar);

        let err = extract_release_tarball(&tarball, &dest, TEST_TAG, TEST_ARCH).unwrap_err();
        assert!(
            err.to_string().contains("backslash"),
            "unexpected error: {err}"
        );
    }
}
