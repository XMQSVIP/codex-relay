//! Parse desktop ASAR data without executing package scripts.
use super::{ArchiveInspection, Error, NativeClientInfo, Result, SourceFile};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::LazyLock,
};

#[cfg(test)]
mod tests;

// Only inspect flat literals at the two desktop initialization sites. Bundlers
// can reorder the properties, quote keys, or use version shorthand.
fn has_native_client_info(source: &str, version: &str) -> bool {
    static INITIALIZER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)
            (?:^|[\s,{\[(])
            (?: (?:clientInfo|"clientInfo"|'clientInfo') \s* :
              | (?P<flag>"--startup-client-info"|'--startup-client-info'|`--startup-client-info`)
                \s* , \s* JSON \s* \. \s* stringify \s* \(
            )
            \s* \{ (?P<fields>[^{}]*) \}
        "#,
        )
        .unwrap()
    });
    source.contains("codex_desktop")
        && INITIALIZER.captures_iter(source).any(|matched| {
            let end = matched.get(0).unwrap().end();
            (matched.name("flag").is_none() || source[end..].trim_start().starts_with(')'))
                && identity_fields(&matched["fields"], version)
        })
}

fn identity_fields(fields: &str, package_version: &str) -> bool {
    fn literal(text: &str) -> Option<&str> {
        let quote = text.chars().next()?;
        match quote {
            '\'' | '"' | '`' => text.strip_prefix(quote)?.strip_suffix(quote),
            _ => None,
        }
    }
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-zA-Z_$][a-zA-Z0-9_$]*(?:\.[a-zA-Z_$][a-zA-Z0-9_$]*)*(?:\(\))?$").unwrap()
    });
    let fields = fields.trim_end();
    let mut name = false;
    let mut title = false;
    let mut version = false;
    for field in fields.strip_suffix(',').unwrap_or(fields).split(',') {
        let (key, value) = match field.trim().split_once(':') {
            Some((key, value)) => (key.trim(), value.trim()),
            None if field.trim() == "version" => ("version", "version"),
            None => return false,
        };
        match literal(key).unwrap_or(key) {
            "name" if !name && literal(value) == Some("codex_desktop") => name = true,
            "title" if !title && literal(value) == Some("Codex Desktop") => title = true,
            "version" if !version => {
                version = literal(value) == Some(package_version)
                    || VERSION.is_match(value)
                        && !matches!(value, "null" | "true" | "false" | "undefined");
                if !version {
                    return false;
                }
            }
            _ => return false,
        }
    }
    name && title && version
}

fn native_client_info(package: &Value, source: &str) -> Option<NativeClientInfo> {
    // Electron app.getVersion() reads package.json, not the Appx or CLI version.
    let version = package["version"].as_str()?;
    if version.is_empty()
        || version.len() > 128
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        || package["name"] != "openai-codex-electron"
        || !matches!(package["productName"].as_str(), Some("Codex" | "ChatGPT"))
        || !has_native_client_info(source, version)
    {
        return None;
    }
    Some(NativeClientInfo {
        name: "codex_desktop".into(),
        title: "Codex Desktop".into(),
        version: version.into(),
    })
}

pub fn inspect_archive(path: &Path) -> Result<ArchiveInspection> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)?;
    let number = |i| u32::from_le_bytes(prefix[i..i + 4].try_into().unwrap()) as u64;
    let header_size = number(4);
    let json_size = number(12);
    if number(0) != 4
        || !(8..=32 * 1024 * 1024).contains(&header_size)
        || json_size > header_size - 8
        || 8 + header_size > length
    {
        return Err(Error::new("ASAR_HEADER", "应用归档头无效。"));
    }
    let mut bytes = vec![0; json_size as usize];
    file.read_exact(&mut bytes)?;
    let header: Value = serde_json::from_slice(&bytes)?;
    let data_start = 8 + header_size;
    let (offset, size) = archive_entry(&header["files"]["package.json"])?;
    if size > 1024 * 1024 {
        return Err(Error::new("ASAR_SIZE", "应用包元数据大小超限。"));
    }
    let package_bytes = read_archive_bytes(&mut file, data_start, offset, size, length)?;
    let package: Value = serde_json::from_slice(&package_bytes)?;
    let main = package["main"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches("./");
    if main.is_empty()
        || main.contains(['\\', ':'])
        || main
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(Error::new("ASAR_ENTRY", "应用包启动入口无效。"));
    }
    let source_directory = main
        .rsplit_once('/')
        .map_or("", |(directory, _)| &main[..directory.len() + 1]);
    let mut entries = Vec::new();
    fn visit(
        node: &Value,
        path: &str,
        depth: usize,
        source_directory: &str,
        entries: &mut Vec<(String, u64, u64)>,
    ) -> Result<()> {
        if depth > 32 {
            return Err(Error::new("ASAR_DEPTH", "应用归档层级超限。"));
        }
        if let Some(files) = node.get("files").and_then(Value::as_object) {
            for (name, child) in files {
                if name.contains(['/', '\\']) || name == ".." {
                    return Err(Error::new("ASAR_PATH", "应用归档路径无效。"));
                }
                // Dependencies are not application startup declarations, even for a root entrypoint.
                if name == "node_modules" {
                    continue;
                }
                visit(
                    child,
                    &if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    },
                    depth + 1,
                    source_directory,
                    entries,
                )?;
            }
        } else if path.starts_with(source_directory)
            && [".js", ".cjs", ".mjs"]
                .iter()
                .any(|suffix| path.ends_with(suffix))
            && node.get("unpacked") != Some(&Value::Bool(true))
        {
            if entries.len() >= 256 {
                return Err(Error::new("ASAR_AMBIGUOUS", "归档候选文件过多。"));
            }
            let (offset, size) = archive_entry(node)?;
            entries.push((path.into(), offset, size));
        }
        Ok(())
    }
    visit(&header, "", 0, source_directory, &mut entries)?;
    if entries.iter().map(|(_, _, size)| size).sum::<u64>() > 128 * 1024 * 1024 {
        return Err(Error::new("ASAR_SIZE", "归档候选文件总大小超限。"));
    }
    if !entries.iter().any(|(path, _, _)| path == main) {
        return Err(Error::new(
            "ASAR_ENTRY",
            "应用包启动入口不在可读取的脚本中。",
        ));
    }
    let mut files = vec![SourceFile {
        path: "package.json".into(),
        sha256: hex::encode(Sha256::digest(&package_bytes)),
    }];
    let mut websocket = false;
    let mut identity = None;
    for (path, offset, size) in entries {
        let bytes = read_archive_bytes(&mut file, data_start, offset, size, length)?;
        let source = String::from_utf8_lossy(&bytes);
        websocket |= source.contains("CODEX_APP_SERVER_WS_URL")
            && source.contains("CODEX_APP_SERVER_FORCE_CLI");
        if let Some(info) = native_client_info(&package, &source)
            && identity.replace(info).is_some()
        {
            return Err(Error::new(
                "ASAR_AMBIGUOUS",
                "存在多个原生客户端初始化文件。",
            ));
        }
        files.push(SourceFile {
            path,
            sha256: hex::encode(Sha256::digest(&bytes)),
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ArchiveInspection {
        source_files: files,
        shared_websocket: websocket,
        native_client_info: identity.ok_or_else(|| {
            Error::new(
                "NATIVE_CLIENT_INFO",
                "无法识别安装包的原生桌面客户端信息；需要适配当前版本。",
            )
        })?,
    })
}

fn archive_entry(node: &Value) -> Result<(u64, u64)> {
    let offset = node["offset"]
        .as_str()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| Error::new("ASAR_OFFSET", "归档偏移无效。"))?;
    let size = node["size"]
        .as_u64()
        .filter(|s| *s <= 32 * 1024 * 1024)
        .ok_or_else(|| Error::new("ASAR_OFFSET", "归档大小无效。"))?;
    if node.get("unpacked") == Some(&Value::Bool(true)) {
        return Err(Error::new("ASAR_PATH", "应用元数据必须位于归档内。"));
    }
    Ok((offset, size))
}

fn read_archive_bytes(
    file: &mut std::fs::File,
    data_start: u64,
    offset: u64,
    size: u64,
    length: u64,
) -> Result<Vec<u8>> {
    let start = data_start
        .checked_add(offset)
        .ok_or_else(|| Error::new("ASAR_OFFSET", "归档偏移溢出。"))?;
    if start.checked_add(size).is_none_or(|end| end > length) {
        return Err(Error::new("ASAR_OFFSET", "归档偏移越界。"));
    }
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}
