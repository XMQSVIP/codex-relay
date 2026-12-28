//! Optional document-to-text adapter. Uploads are resolved before account routing.
//! Parse untrusted documents in a disposable copy of this binary, never in the service.
use crate::error::{Error, Result};
use calamine::{Data, Reader, SheetType, SheetVisible, Xlsx};
use std::{
    io::{self, Cursor, Read, Write},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MIB: usize = 1024 * 1024;
const MAX_TEXT: usize = 2 * MIB;
const MAX_MEMORY: usize = 768 * MIB;

fn invalid() -> Error {
    Error::new(
        "INVALID_INPUT",
        "文档无法提取文字、受保护或超过解析限制。请上传 UTF-8 文本，扫描件请转为图片。",
    )
}

pub(crate) fn format(name: &str, mime: &str) -> Option<&'static str> {
    match mime {
        "application/pdf" => Some("pdf"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "" | "application/octet-stream" => {
            let ext = name.rsplit_once('.')?.1;
            ["pdf", "docx", "xlsx"]
                .into_iter()
                .find(|f| ext.eq_ignore_ascii_case(f))
        }
        _ => None,
    }
}

pub(crate) async fn convert(format: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let run = async {
        let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
        cmd.args(["document-worker", format])
            .env_clear()
            .env("TOKIO_WORKER_THREADS", "1")
            .env("RAYON_NUM_THREADS", "1")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        let mut child = cmd.spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(bytes).await?;
        drop(stdin);
        // Only accept a complete length-prefixed response from a successful worker.
        let mut stdout = child.stdout.take().unwrap();
        let len = stdout.read_u32().await? as usize;
        if !(1..=MAX_TEXT).contains(&len) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut text = Vec::with_capacity(len);
        stdout.take((len + 1) as u64).read_to_end(&mut text).await?;
        if text.len() != len || !child.wait().await?.success() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok::<_, io::Error>(text)
    };
    tokio::time::timeout(Duration::from_secs(12), run)
        .await
        .map_err(|_| invalid())?
        .map_err(|_| invalid())
}

// Darwin does not provide an enforceable RLIMIT_AS. Watch the worker's RSS
// instead. This is a sampled guard, not a hard reservation or a sandbox.
#[cfg(target_os = "macos")]
fn limit_memory() -> Result<()> {
    fn within_limit() -> bool {
        // SAFETY: proc_taskinfo is POD and libproc receives the exact buffer size.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        let count = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        count == size && info.pti_resident_size <= MAX_MEMORY as u64
    }
    if !within_limit() {
        return Err(invalid());
    }
    std::thread::Builder::new()
        .spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(10));
                if !within_limit() {
                    std::process::exit(1);
                }
            }
        })
        .map_err(|_| invalid())?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn limit_memory() -> Result<()> {
    let resource = libc::RLIMIT_AS;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: current process only, both calls receive an initialized, valid rlimit.
    if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
        return Err(invalid());
    }
    limit.rlim_cur = limit.rlim_cur.min(MAX_MEMORY as libc::rlim_t);
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
fn limit_memory() -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::{JobObjects::*, Threading::GetCurrentProcess};
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.ProcessMemoryLimit = MAX_MEMORY;
    // SAFETY: the worker owns the unnamed job and retains it throughout parsing.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(invalid());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(raw, GetCurrentProcess()) == 0
        {
            return Err(invalid());
        }
        Ok(job)
    }
}

pub fn run_document_worker(format: &str) -> Result<()> {
    #[cfg(unix)]
    limit_memory()?;
    #[cfg(windows)]
    let _job = limit_memory()?;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((crate::media::MEDIA_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    let text = extract(format, &bytes).map_err(|_| invalid())?;
    let mut out = io::stdout().lock();
    out.write_all(&(text.len() as u32).to_be_bytes())
        .and_then(|_| out.write_all(&text))
        .map_err(|_| invalid())
}

type Parsed<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Default)]
struct Text(Vec<u8>);
impl Write for Text {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > MAX_TEXT - self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn extract(format: &str, bytes: &[u8]) -> Parsed<Vec<u8>> {
    if bytes.len() > crate::media::MEDIA_LIMIT {
        return Err("size".into());
    }
    let mut text = Text::default();
    match format {
        "pdf" if bytes.starts_with(b"%PDF-") => {
            let doc = pdf_extract::Document::load_mem(bytes)?;
            if doc.is_encrypted() {
                return Err("protected".into());
            }
            let mut output = pdf_extract::PlainTextOutput::new(&mut text as &mut dyn Write);
            pdf_extract::output_doc(&doc, &mut output)?;
        }
        "docx" | "xlsx" => {
            // Bound actual inflation as well as central-directory sizes. Never unpack to disk.
            let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
            if zip.len() > 1024 {
                return Err("entries".into());
            }
            let mut remaining = (32 * MIB) as u64;
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i)?;
                let size = entry.size();
                if entry.encrypted()
                    || size > remaining.min((16 * MIB) as u64)
                    || io::copy(
                        &mut Read::by_ref(&mut entry).take(size + 1),
                        &mut io::sink(),
                    )? != size
                {
                    return Err("archive".into());
                }
                remaining -= size;
            }
            if format == "docx" {
                let mut xml = String::new();
                zip.by_name("word/document.xml")?.read_to_string(&mut xml)?;
                word(&xml, &mut text)?;
            } else {
                zip.by_name("xl/workbook.xml")?;
                spreadsheet(bytes, &mut text)?;
            }
        }
        _ => return Err("type".into()),
    }
    if std::str::from_utf8(&text.0)?.trim().is_empty() || text.0.contains(&0) {
        return Err("empty".into());
    }
    Ok(text.0)
}

fn word(xml: &str, text: &mut Text) -> Parsed<()> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 200_000,
            ..Default::default()
        },
    )?;
    for node in doc.descendants().filter(|n| n.is_element()) {
        let tag = node.tag_name();
        if !matches!(
            tag.namespace(),
            Some(
                "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
                    | "http://purl.oclc.org/ooxml/wordprocessingml/main"
            )
        ) {
            continue;
        }
        match tag.name() {
            "t" => text.write_all(node.text().unwrap_or_default().as_bytes())?,
            "p" | "br" | "cr" | "tr" => text.write_all(b"\n")?,
            "tab" | "tc" => text.write_all(b"\t")?,
            _ => (),
        }
    }
    Ok(())
}

fn spreadsheet(bytes: &[u8], text: &mut Text) -> Parsed<()> {
    let mut book = Xlsx::new(Cursor::new(bytes))?;
    let mut cells = 0;
    for sheet in book.sheets_metadata().to_vec() {
        if sheet.visible != SheetVisible::Visible || sheet.typ != SheetType::WorkSheet {
            continue;
        }
        // Streaming cell coordinates avoid allocating a dense range for sparse workbooks.
        let mut reader = book.worksheet_cells_reader(&sheet.name)?;
        let mut first = true;
        while let Some(cell) = reader.next_cell_with_formula()? {
            cells += 1;
            if cells > 200_000 {
                return Err("cells".into());
            }
            let value = Data::from(cell.value).to_string();
            if value.is_empty() && cell.formula.is_none() {
                continue;
            }
            if first {
                writeln!(text, "[{}]", sheet.name)?;
                first = false;
            }
            let (row, col) = cell.pos;
            write!(
                text,
                "R{}C{}\t{}",
                u64::from(row) + 1,
                u64::from(col) + 1,
                value
            )?;
            if let Some(formula) = cell.formula {
                write!(text, "\t={formula}")?;
            }
            writeln!(text)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detection_respects_mime_and_rejects_wrong_or_empty_inputs() {
        assert_eq!(format("A.PDF", "application/octet-stream"), Some("pdf"));
        assert_eq!(format("x", "application/pdf"), Some("pdf"));
        assert_eq!(format("a.docx", "image/jpeg"), None);
        assert_eq!(format("a.doc", ""), None);
        for kind in ["docx", "xlsx", "pdf", "doc"] {
            assert!(extract(kind, b"not a document").is_err());
        }
        let mut text = Text::default();
        assert!(text.write_all(&vec![1; MAX_TEXT + 1]).is_err());
        assert!(text.0.is_empty());
    }
    #[test]
    fn word_reads_only_document_content_in_order() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>first</w:t><w:tab/><w:delText>deleted</w:delText><w:t>文档</w:t></w:r></w:p><w:p><w:r><w:t>last</w:t></w:r></w:p></w:body></w:document>"#.as_bytes()).unwrap();
        zip.start_file(
            "word/comments.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"private").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        assert_eq!(
            String::from_utf8(extract("docx", &bytes).unwrap())
                .unwrap()
                .trim(),
            "first\t文档\nlast"
        );
        assert!(extract("xlsx", &bytes).is_err());
    }
}
