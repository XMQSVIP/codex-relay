use super::{Target, cancelled, download::MAX_UNPACKED_BYTES};
use crate::error::{Error, Result};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path},
};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_BINARY_BYTES: u64 = 1024 * 1024 * 1024;

// Only the predetermined executable is created. Never use an archive path as
// a destination, including on Windows where case and path aliases can collide.
fn write_binary(
    mut input: impl Read,
    directory: &Path,
    target: Target,
    cancel: &CancellationToken,
) -> Result<u64> {
    let destination = directory.join(target.executable_paths()[0]);
    std::fs::create_dir_all(destination.parent().unwrap())?;
    let mut output = File::create_new(destination)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut written = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let length = input.read(&mut buffer).map_err(|_| invalid())?;
        if length == 0 {
            break;
        }
        written += length as u64;
        if written > MAX_BINARY_BYTES {
            return Err(invalid());
        }
        output.write_all(&buffer[..length])?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        output.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(written)
}

pub(super) fn decompress(
    archive: &Path,
    directory: &Path,
    target: Target,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut decoder =
        zstd::stream::read::Decoder::new(File::open(archive)?).map_err(|_| invalid())?;
    decoder.window_log_max(27).map_err(|_| invalid())?;
    write_binary(decoder, directory, target, cancel)?;
    Ok(())
}

pub(super) fn extract(
    archive: &Path,
    directory: &Path,
    target: Target,
    cancel: &CancellationToken,
) -> Result<()> {
    let decoder = flate2::read::GzDecoder::new(File::open(archive)?);
    let mut archive = tar::Archive::new(decoder);
    let prefix = format!("package/vendor/{}", target.triple);
    let mut found = false;
    let mut total = 0u64;
    for (index, entry) in archive.entries().map_err(|_| invalid())?.enumerate() {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if index >= 4096 {
            return Err(invalid());
        }
        let entry = entry.map_err(|_| invalid())?;
        let path = entry.path().map_err(|_| invalid())?;
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
            || path
                .to_str()
                .is_none_or(|p| p.len() > 512 || p.contains('\\'))
        {
            return Err(invalid());
        }
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(invalid());
        }
        let size = entry.size();
        total = total.checked_add(size).ok_or_else(invalid)?;
        if total > MAX_UNPACKED_BYTES {
            return Err(invalid());
        }
        let Ok(relative) = path.strip_prefix(&prefix) else {
            continue;
        };
        if !target
            .executable_paths()
            .iter()
            .any(|p| relative == Path::new(p))
        {
            continue;
        }
        if found
            || !kind.is_file()
            || size > MAX_BINARY_BYTES
            || (target.os != "windows"
                && entry.header().mode().map_err(|_| invalid())? & 0o111 == 0)
            || write_binary(entry, directory, target, cancel)? != size
        {
            return Err(invalid());
        }
        found = true;
    }
    // Consume the gzip trailer, so malformed/truncated streams cannot look complete.
    let mut decoder = archive.into_inner();
    std::io::copy(
        &mut Read::by_ref(&mut decoder).take(1024 * 1024),
        &mut std::io::sink(),
    )
    .map_err(|_| invalid())?;
    if !found || decoder.read(&mut [0u8; 1]).map_err(|_| invalid())? != 0 {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn executable(directory: &Path, target: Target) -> Result<String> {
    let relative = target.executable_paths()[0];
    let path = directory.join(relative);
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid());
    }
    let mut file = File::open(&path)?;
    let mut header = [0u8; 64];
    file.read_exact(&mut header).map_err(|_| invalid())?;
    let arm = target.arch == "arm64";
    let valid = match target.os {
        "linux" => {
            header[..7] == *b"\x7fELF\x02\x01\x01"
                && u16::from_le_bytes([header[18], header[19]]) == if arm { 183 } else { 62 }
        }
        "macos" => {
            header[..4] == *b"\xcf\xfa\xed\xfe"
                && u32::from_le_bytes(header[4..8].try_into().unwrap())
                    == if arm { 0x0100000c } else { 0x01000007 }
                && header[12..16] == 2u32.to_le_bytes()
        }
        "windows" if header[..2] == *b"MZ" => {
            let offset = u32::from_le_bytes(header[60..64].try_into().unwrap());
            let mut pe = [0u8; 26];
            file.seek(SeekFrom::Start(offset.into()))
                .map_err(|_| invalid())?;
            file.read_exact(&mut pe).map_err(|_| invalid())?;
            pe[..4] == *b"PE\0\0"
                && pe[24..26] == 0x20bu16.to_le_bytes()
                && u16::from_le_bytes([pe[4], pe[5]]) == if arm { 0xaa64 } else { 0x8664 }
        }
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }
    Ok(relative.into())
}

fn invalid() -> Error {
    Error::new(
        "CODEX_ARCHIVE",
        "Codex 安装包结构、架构或文件内容无效，未更改当前版本。",
    )
}
