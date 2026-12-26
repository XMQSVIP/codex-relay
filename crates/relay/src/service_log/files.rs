use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use super::Config;

#[derive(Clone, Copy)]
pub(super) enum Stream {
    Stdout,
    Stderr,
}

pub(super) struct Logs {
    dir: PathBuf,
    port: u16,
    config: Config,
    // A launcher only holds its startup lock until the service is ready. This
    // separate lock protects the files until the writer drains on shutdown.
    _lock: File,
}

impl Logs {
    pub(super) fn open(dir: PathBuf, port: u16, config: Config) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        check_dir(&dir)?;
        let mut logs = Self {
            config,
            _lock: lock(&dir, port)?,
            dir,
            port,
        };
        logs.configure(config)?;
        Ok(logs)
    }
    pub(super) fn clear(&self) -> io::Result<()> {
        check_dir(&self.dir)?;
        for path in [Stream::Stdout, Stream::Stderr]
            .into_iter()
            .flat_map(|stream| self.paths(stream))
        {
            if regular_file(&path)?.is_some() {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
    pub(super) fn configure(&mut self, config: Config) -> io::Result<()> {
        self.config = config;
        self.clean(SystemTime::now())?;
        for stream in [Stream::Stdout, Stream::Stderr] {
            for (i, path) in self.paths(stream).iter().enumerate() {
                if let Some(meta) = regular_file(path)? {
                    if i > usize::from(config.backups) {
                        fs::remove_file(path)?;
                    } else if meta.len() > config.bytes() {
                        keep_tail(path, config.bytes())?;
                    }
                }
            }
        }
        Ok(())
    }

    fn paths(&self, stream: Stream) -> [PathBuf; 3] {
        let kind = match stream {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        };
        ["", ".1", ".2"].map(|suffix| {
            self.dir
                .join(format!("launcher-{}.{kind}.log{suffix}", self.port))
        })
    }

    pub(super) fn append(&self, stream: Stream, mut line: String) -> io::Result<()> {
        check_dir(&self.dir)?;
        let limit = self.config.bytes();
        if line.len() as u64 > limit {
            let marker = "… [truncated]\n";
            let mut end = limit as usize - marker.len();
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push_str(marker);
        }
        let [current, recent, older] = self.paths(stream);
        // Do not keep an open handle across renames (in particular on Windows).
        if regular_file(&current)?.is_some_and(|m| m.len() > limit - line.len() as u64) {
            if self.config.backups == 0 {
                fs::remove_file(&current)?;
            } else {
                if regular_file(&recent)?.is_some() && self.config.backups == 2 {
                    regular_file(&older)?;
                    fs::rename(&recent, older)?;
                }
                fs::rename(&current, recent)?;
            }
        }
        open_file(&current)?.write_all(line.as_bytes())
    }

    pub(super) fn clean(&self, now: SystemTime) -> io::Result<()> {
        check_dir(&self.dir)?;
        let max_age = Duration::from_secs(u64::from(self.config.retention_days) * 86400);
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Some(port) = entry.file_name().to_str().and_then(log_port) else {
                continue;
            };
            let path = entry.path();
            if port == self.port {
                if expired(&path, now, max_age)? {
                    fs::remove_file(path)?;
                }
            } else if expired(&path, now, max_age).unwrap_or(false) {
                // Other ports are best-effort. Lock and recheck in case another
                // instance has opened or rotated this path since the scan.
                let Ok(_guard) = lock(&self.dir, port) else {
                    continue;
                };
                if expired(&path, now, max_age).unwrap_or(false) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    }
}

fn log_port(name: &str) -> Option<u16> {
    let (port, suffix) = name.strip_prefix("launcher-")?.split_once('.')?;
    let stream = suffix
        .strip_suffix(".1")
        .or_else(|| suffix.strip_suffix(".2"))
        .unwrap_or(suffix);
    let value = port.parse::<u16>().ok()?;
    (value >= 1024 && port == value.to_string() && matches!(stream, "stdout.log" | "stderr.log"))
        .then_some(value)
}

fn expired(path: &Path, now: SystemTime, max_age: Duration) -> io::Result<bool> {
    let Some(meta) = regular_file(path)? else {
        return Ok(false);
    };
    Ok(now
        .duration_since(meta.modified()?)
        .is_ok_and(|age| age >= max_age))
}

fn lock(dir: &Path, port: u16) -> io::Result<File> {
    let path = dir.join(format!("launcher-{port}.logs.lock"));
    regular_file(&path)?;
    let file = open_file(&path)?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

fn check_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || is_link(&meta) {
        return Err(io::Error::other("unexpected log directory"));
    }
    Ok(())
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn regular_file(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !is_link(&meta) => {
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                return Err(io::Error::other("unexpected linked log file"));
            }
            Ok(Some(meta))
        }
        Ok(_) => Err(io::Error::other("unexpected log file type")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn open_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

// Preserve the most recent bytes of a pre-existing unbounded log. Replace it
// only after the copy succeeds, without reading the whole file into memory.
fn keep_tail(path: &Path, limit: u64) -> io::Result<()> {
    let mut tail = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let mut source = File::open(path)?;
    source.seek(SeekFrom::End(-(limit as i64)))?;
    io::copy(&mut source.take(limit), tail.as_file_mut())?;
    tail.persist(path)?;
    Ok(())
}
