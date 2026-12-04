//! DOCX preview and surgical editing support:
//! - Pure-Rust ZIP/XML reader turning Word documents into structured Markdown for editing
//!   and instant text fallback.
//! - Diff-preserving OOXML writer that patches `word/document.xml` in place inside the
//!   existing `.docx` archive, keeping styles, theme, headers, footers, media, page setup,
//!   and untouched paragraphs verbatim.
//! - Cached LibreOffice PDF conversion for full-fidelity page view (including live preview
//!   of unsaved in-memory edits).
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    fs,
    hash::{Hash, Hasher},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression};

const MAX_DOCX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_XML_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CacheFingerprint {
    Disk {
        len: u64,
        modified: Option<SystemTime>,
    },
    Draft(u64),
}

struct PdfCache {
    dir: tempfile::TempDir,
    entries: Mutex<HashMap<PathBuf, (CacheFingerprint, PathBuf)>>,
    serial: AtomicU64,
}

static PDF_CACHE: OnceLock<io::Result<PdfCache>> = OnceLock::new();

fn pdf_cache() -> io::Result<&'static PdfCache> {
    match PDF_CACHE.get_or_init(|| {
        Ok(PdfCache {
            dir: tempfile::Builder::new().prefix("herdr-docx-").tempdir()?,
            entries: Mutex::new(HashMap::new()),
            serial: AtomicU64::new(1),
        })
    }) {
        Ok(cache) => Ok(cache),
        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
    }
}

fn disk_fingerprint(path: &Path) -> io::Result<CacheFingerprint> {
    let meta = path.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("Choose a regular file"));
    }
    if meta.len() > MAX_DOCX_BYTES {
        return Err(io::Error::other("DOCX file exceeds 64 MiB preview limit"));
    }
    Ok(CacheFingerprint::Disk {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn hash_str(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

pub(super) fn invalidate_pdf_cache(path: &Path) {
    if let Ok(cache) = pdf_cache() {
        if let Ok(mut entries) = cache.entries.lock() {
            if let Some((_, old_pdf)) = entries.remove(path) {
                cleanup_job_dir(cache.dir.path(), &old_pdf);
            }
        }
    }
}

fn cleanup_job_dir(root: &Path, pdf_path: &Path) {
    if let Some(job_dir) = pdf_path.parent().and_then(Path::parent) {
        if job_dir.starts_with(root) && job_dir != root {
            let _ = fs::remove_dir_all(job_dir);
        }
    }
}

/// Converts a `.docx` file (or unsaved edited Markdown draft) to a cached PDF via LibreOffice.
/// Returns `io::ErrorKind::NotFound` if LibreOffice is not installed so callers can fall back.
pub(super) fn convert_to_pdf(path: &Path, draft_markdown: Option<&str>) -> io::Result<PathBuf> {
    let fp = match draft_markdown {
        Some(md) => CacheFingerprint::Draft(hash_str(md)),
        None => disk_fingerprint(path)?,
    };
    let cache = pdf_cache()?;
    if let Ok(entries) = cache.entries.lock() {
        if let Some((cached_fp, pdf_path)) = entries.get(path) {
            if *cached_fp == fp && pdf_path.is_file() {
                return Ok(pdf_path.clone());
            }
        }
    }

    let id = cache.serial.fetch_add(1, Ordering::Relaxed);
    let job_dir = cache.dir.path().join(format!("job-{id}"));
    let profile_dir = job_dir.join("profile");
    let out_dir = job_dir.join("out");
    fs::create_dir_all(&profile_dir)?;
    fs::create_dir_all(&out_dir)?;

    let source_path = if let Some(md) = draft_markdown {
        let patched = build_patched_docx(path, md)?;
        let draft_path = job_dir.join("draft.docx");
        fs::write(&draft_path, patched)?;
        draft_path
    } else {
        path.to_owned()
    };

    let result = run_libreoffice(&profile_dir, &out_dir, &source_path);
    let _ = fs::remove_dir_all(&profile_dir);
    if draft_markdown.is_some() {
        let _ = fs::remove_file(&source_path);
    }
    let pdf_path = match result {
        Ok(pdf) => pdf,
        Err(err) => {
            let _ = fs::remove_dir_all(&job_dir);
            return Err(err);
        }
    };

    if let Ok(mut entries) = cache.entries.lock() {
        if let Some((_, old_pdf)) = entries.insert(path.to_owned(), (fp, pdf_path.clone())) {
            if old_pdf != pdf_path {
                cleanup_job_dir(cache.dir.path(), &old_pdf);
            }
        }
    }
    Ok(pdf_path)
}

fn file_url(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut url = String::with_capacity(raw.len() + 16);
    #[cfg(windows)]
    {
        url.push_str("file:///");
    }
    #[cfg(not(windows))]
    {
        url.push_str("file://");
    }
    for byte in raw.as_bytes() {
        match byte {
            b'\\' if cfg!(windows) => url.push('/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => {
                url.push(*byte as char)
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(url, "%{byte:02X}");
            }
        }
    }
    url
}

fn run_libreoffice(profile_dir: &Path, out_dir: &Path, path: &Path) -> io::Result<PathBuf> {
    let user_install = format!("-env:UserInstallation={}", file_url(profile_dir));
    let mut last_not_found = None;
    let mut child = None;
    for program in ["libreoffice", "soffice"] {
        let mut cmd = crate::noninteractive_process::command(program);
        cmd.env("LC_ALL", "C")
            .arg("--headless")
            .arg("--nologo")
            .arg("--nodefault")
            .arg("--nolockcheck")
            .arg("--norestore")
            .arg(&user_install)
            .arg("--convert-to")
            .arg("pdf")
            .arg("--outdir")
            .arg(out_dir)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(spawned) => {
                child = Some(spawned);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                last_not_found = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    let Some(mut child) = child else {
        return Err(last_not_found.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "DOCX page preview requires LibreOffice on the workspace host",
            )
        }));
    };

    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io::Error::other("LibreOffice could not convert DOCX file"));
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(25) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("DOCX conversion timed out"));
        }
        thread::sleep(Duration::from_millis(20));
    }

    let expected = path
        .file_stem()
        .map(|stem| out_dir.join(format!("{}.pdf", stem.to_string_lossy())));
    if let Some(expected) = expected.filter(|p| p.is_file()) {
        return Ok(expected);
    }
    for entry in fs::read_dir(out_dir)?.flatten() {
        let candidate = entry.path();
        if candidate
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
        {
            return Ok(candidate);
        }
    }
    Err(io::Error::other("LibreOffice did not produce a PDF"))
}

fn read_docx_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let _ = disk_fingerprint(path)?;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_DOCX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DOCX_BYTES {
        return Err(io::Error::other("DOCX file exceeds 64 MiB preview limit"));
    }
    Ok(bytes)
}

/// Extracts `word/document.xml` from a `.docx` archive and converts it to editable Markdown.
pub(super) fn extract_markdown(path: &Path) -> io::Result<String> {
    let bytes = read_docx_bytes(path)?;
    let xml = read_zip_entry(&bytes, "word/document.xml")?;
    let xml = String::from_utf8(xml)
        .map_err(|_| io::Error::other("DOCX document.xml is not valid UTF-8"))?;
    Ok(document_xml_to_markdown(&xml))
}

/// Builds a patched `.docx` archive preserving all non-document entries and untouched XML blocks.
pub(super) fn build_patched_docx(path: &Path, markdown: &str) -> io::Result<Vec<u8>> {
    let archive = read_docx_bytes(path)?;
    let original_xml = read_zip_entry(&archive, "word/document.xml")?;
    let original_xml = String::from_utf8(original_xml)
        .map_err(|_| io::Error::other("DOCX document.xml is not valid UTF-8"))?;
    let patched_xml = patch_document_xml(&original_xml, markdown)?;
    rewrite_zip_entry(&archive, "word/document.xml", patched_xml.as_bytes())
}

// ---------- Bounded ZIP reader & surgical entry rewriter ----------

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let slice = data.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let slice = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

struct ZipEntry<'a> {
    name: &'a [u8],
    version_made: u16,
    version_needed: u16,
    flags: u16,
    method: u16,
    mod_time: u16,
    mod_date: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    extra: &'a [u8],
    comment: &'a [u8],
    internal_attr: u16,
    external_attr: u32,
    raw_payload: &'a [u8],
}

fn parse_zip_entries(archive: &[u8]) -> io::Result<Vec<ZipEntry<'_>>> {
    if archive.len() < 22 {
        return Err(io::Error::other("Invalid DOCX archive"));
    }
    let min_eocd = archive.len().saturating_sub(22 + 65_535);
    let mut eocd = None;
    for pos in (min_eocd..=archive.len() - 22).rev() {
        if archive[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = read_u16_le(archive, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == archive.len() {
                eocd = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd.ok_or_else(|| io::Error::other("DOCX archive is missing central directory"))?;
    let cd_size = read_u32_le(archive, eocd + 12)
        .ok_or_else(|| io::Error::other("Corrupt DOCX central directory"))?
        as usize;
    let cd_offset = read_u32_le(archive, eocd + 16)
        .ok_or_else(|| io::Error::other("Corrupt DOCX central directory"))?
        as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= archive.len())
        .ok_or_else(|| io::Error::other("Corrupt DOCX central directory bounds"))?;

    let mut entries = Vec::new();
    let mut cursor = cd_offset;
    while cursor + 46 <= cd_end {
        if archive[cursor..cursor + 4] != [0x50, 0x4b, 0x01, 0x02] {
            break;
        }
        let version_made = read_u16_le(archive, cursor + 4).unwrap_or(20);
        let version_needed = read_u16_le(archive, cursor + 6).unwrap_or(20);
        let flags = read_u16_le(archive, cursor + 8).unwrap_or(0);
        let method = read_u16_le(archive, cursor + 10).unwrap_or(u16::MAX);
        let mod_time = read_u16_le(archive, cursor + 12).unwrap_or(0);
        let mod_date = read_u16_le(archive, cursor + 14).unwrap_or(0);
        let crc32 = read_u32_le(archive, cursor + 16).unwrap_or(0);
        let compressed_size = read_u32_le(archive, cursor + 20).unwrap_or(0);
        let uncompressed_size = read_u32_le(archive, cursor + 24).unwrap_or(0);
        let name_len = read_u16_le(archive, cursor + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(archive, cursor + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(archive, cursor + 32).unwrap_or(0) as usize;
        let internal_attr = read_u16_le(archive, cursor + 36).unwrap_or(0);
        let external_attr = read_u32_le(archive, cursor + 38).unwrap_or(0);
        let local_offset = read_u32_le(archive, cursor + 42).unwrap_or(0) as usize;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let extra_end = name_end + extra_len;
        let comment_end = extra_end + comment_len;
        if comment_end > cd_end {
            return Err(io::Error::other("Corrupt DOCX central directory entry"));
        }
        if local_offset + 30 > archive.len()
            || archive[local_offset..local_offset + 4] != [0x50, 0x4b, 0x03, 0x04]
        {
            return Err(io::Error::other("Corrupt DOCX local file header"));
        }
        let local_name_len = read_u16_le(archive, local_offset + 26).unwrap_or(0) as usize;
        let local_extra_len = read_u16_le(archive, local_offset + 28).unwrap_or(0) as usize;
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let data_end = data_start
            .checked_add(compressed_size as usize)
            .filter(|&end| end <= archive.len())
            .ok_or_else(|| io::Error::other("Corrupt DOCX entry bounds"))?;

        entries.push(ZipEntry {
            name: &archive[name_start..name_end],
            version_made,
            version_needed,
            flags,
            method,
            mod_time,
            mod_date,
            crc32,
            compressed_size,
            uncompressed_size,
            extra: &archive[name_end..extra_end],
            comment: &archive[extra_end..comment_end],
            internal_attr,
            external_attr,
            raw_payload: &archive[data_start..data_end],
        });
        cursor = comment_end;
    }
    Ok(entries)
}

fn read_zip_entry(archive: &[u8], target: &str) -> io::Result<Vec<u8>> {
    let entries = parse_zip_entries(archive)?;
    let entry = entries
        .into_iter()
        .find(|e| e.name == target.as_bytes())
        .ok_or_else(|| io::Error::other(format!("DOCX archive does not contain {target}")))?;
    match entry.method {
        0 => {
            if entry.raw_payload.len() as u64 > MAX_XML_BYTES {
                return Err(io::Error::other("DOCX content exceeds preview limit"));
            }
            Ok(entry.raw_payload.to_vec())
        }
        8 => {
            let mut out = Vec::new();
            DeflateDecoder::new(entry.raw_payload)
                .take(MAX_XML_BYTES + 1)
                .read_to_end(&mut out)?;
            if out.len() as u64 > MAX_XML_BYTES {
                return Err(io::Error::other("DOCX content exceeds preview limit"));
            }
            Ok(out)
        }
        method => Err(io::Error::other(format!(
            "Unsupported DOCX compression method ({method})"
        ))),
    }
}

fn rewrite_zip_entry(archive: &[u8], target: &str, replacement: &[u8]) -> io::Result<Vec<u8>> {
    let entries = parse_zip_entries(archive)?;
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(replacement)?;
    let compressed_replacement = encoder.finish()?;
    let replacement_crc = crc32_ieee(replacement);

    let mut out = Vec::with_capacity(archive.len() + compressed_replacement.len());
    let mut central = Vec::new();
    let mut replaced = false;

    let count = u16::try_from(entries.len())
        .map_err(|_| io::Error::other("DOCX archive has too many entries"))?;

    for entry in entries {
        let local_offset = u32::try_from(out.len())
            .map_err(|_| io::Error::other("DOCX archive exceeds 4 GiB ZIP limit"))?;
        let is_target = entry.name == target.as_bytes();
        // Clear data-descriptor flag (bit 3) since exact CRC and sizes are written up front.
        let flags = entry.flags & !0x0008;
        let (method, crc32, comp_size, uncomp_size, payload, extra) = if is_target {
            replaced = true;
            (
                8u16,
                replacement_crc,
                u32::try_from(compressed_replacement.len())
                    .map_err(|_| io::Error::other("DOCX XML exceeds ZIP limit"))?,
                u32::try_from(replacement.len())
                    .map_err(|_| io::Error::other("DOCX XML exceeds ZIP limit"))?,
                compressed_replacement.as_slice(),
                &[][..],
            )
        } else {
            (
                entry.method,
                entry.crc32,
                entry.compressed_size,
                entry.uncompressed_size,
                entry.raw_payload,
                entry.extra,
            )
        };

        let name_len = u16::try_from(entry.name.len())
            .map_err(|_| io::Error::other("ZIP entry name too long"))?;
        let extra_len =
            u16::try_from(extra.len()).map_err(|_| io::Error::other("ZIP extra field too long"))?;
        let comment_len = u16::try_from(entry.comment.len())
            .map_err(|_| io::Error::other("ZIP comment too long"))?;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&entry.version_needed.max(20).to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&entry.mod_time.to_le_bytes());
        out.extend_from_slice(&entry.mod_date.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(entry.name);
        out.extend_from_slice(payload);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&entry.version_made.to_le_bytes());
        central.extend_from_slice(&entry.version_needed.max(20).to_le_bytes());
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&entry.mod_time.to_le_bytes());
        central.extend_from_slice(&entry.mod_date.to_le_bytes());
        central.extend_from_slice(&crc32.to_le_bytes());
        central.extend_from_slice(&comp_size.to_le_bytes());
        central.extend_from_slice(&uncomp_size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&extra_len.to_le_bytes());
        central.extend_from_slice(&comment_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&entry.internal_attr.to_le_bytes());
        central.extend_from_slice(&entry.external_attr.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(entry.name);
        central.extend_from_slice(extra);
        central.extend_from_slice(entry.comment);
    }

    if !replaced {
        return Err(io::Error::other(format!(
            "DOCX archive does not contain {target}"
        )));
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| io::Error::other("DOCX archive exceeds 4 GiB ZIP limit"))?;
    let cd_size = u32::try_from(central.len())
        .map_err(|_| io::Error::other("DOCX central directory exceeds ZIP limit"))?;
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

// ---------- OOXML -> Markdown extraction ----------

#[derive(Default)]
struct ParagraphState {
    heading: Option<u8>,
    list_item: bool,
    text: String,
    in_run: bool,
    bold: bool,
    italic: bool,
    code: bool,
    in_text: bool,
    run_text: String,
}

impl ParagraphState {
    fn flush_run(&mut self) {
        if self.run_text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.run_text);
        let leading: String = text.chars().take_while(|c| c.is_whitespace()).collect();
        let trailing: String = text
            .chars()
            .rev()
            .take_while(|c| c.is_whitespace())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let core = text.trim();
        if core.is_empty() {
            self.text.push_str(&text);
            return;
        }
        self.text.push_str(&leading);
        if self.code && !core.contains('`') {
            self.text.push('`');
            self.text.push_str(core);
            self.text.push('`');
        } else if self.bold && self.italic {
            self.text.push_str("***");
            self.text.push_str(core);
            self.text.push_str("***");
        } else if self.bold {
            self.text.push_str("**");
            self.text.push_str(core);
            self.text.push_str("**");
        } else if self.italic {
            self.text.push('*');
            self.text.push_str(core);
            self.text.push('*');
        } else {
            self.text.push_str(core);
        }
        self.text.push_str(&trailing);
    }

    fn finish(mut self) -> String {
        self.flush_run();
        let content = self.text.trim();
        if content.is_empty() {
            return String::new();
        }
        if let Some(level) = self.heading {
            let hashes = "#".repeat(usize::from(level.clamp(1, 6)));
            format!("{hashes} {content}")
        } else if self.list_item {
            format!("- {content}")
        } else {
            content.to_owned()
        }
    }
}

fn document_xml_to_markdown(xml: &str) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell: Vec<String> = Vec::new();
    let mut table_depth = 0usize;
    let mut in_cell = false;
    let mut paragraph: Option<ParagraphState> = None;

    let bytes = xml.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            let Some(rel_end) = xml[pos..].find('>') else {
                break;
            };
            let tag = &xml[pos + 1..pos + rel_end];
            pos += rel_end + 1;
            if tag.starts_with('?') || tag.starts_with('!') {
                continue;
            }
            let closing = tag.starts_with('/');
            let self_closing = tag.ends_with('/');
            let inner = tag.trim_start_matches('/').trim_end_matches('/').trim();
            let (raw_name, attrs) = match inner.find(|c: char| c.is_ascii_whitespace()) {
                Some(idx) => (&inner[..idx], &inner[idx..]),
                None => (inner, ""),
            };
            let name = raw_name.rsplit(':').next().unwrap_or(raw_name);

            if closing {
                match name {
                    "t" | "delText" | "instrText" => {
                        if let Some(p) = &mut paragraph {
                            p.in_text = false;
                        }
                    }
                    "r" => {
                        if let Some(p) = &mut paragraph {
                            p.flush_run();
                            p.in_run = false;
                            p.bold = false;
                            p.italic = false;
                            p.code = false;
                        }
                    }
                    "p" => {
                        if let Some(p) = paragraph.take() {
                            let line = p.finish();
                            if !line.is_empty() {
                                if in_cell {
                                    current_cell.push(line);
                                } else {
                                    blocks.push(line);
                                }
                            }
                        }
                    }
                    "tc" => {
                        if in_cell && table_depth == 1 {
                            let cell = current_cell.join(" ").replace('|', "\\|");
                            current_row.push(cell);
                            current_cell.clear();
                            in_cell = false;
                        }
                    }
                    "tr" => {
                        if table_depth == 1 && !current_row.is_empty() {
                            table_rows.push(std::mem::take(&mut current_row));
                        }
                    }
                    "tbl" if table_depth > 0 => {
                        table_depth -= 1;
                        if table_depth == 0 && !table_rows.is_empty() {
                            blocks.push(format_markdown_table(&table_rows));
                            table_rows.clear();
                        }
                    }
                    _ => {}
                }
                continue;
            }

            match name {
                "tbl" if !self_closing => {
                    table_depth += 1;
                }
                "tr" if !self_closing && table_depth == 1 => {
                    current_row.clear();
                }
                "tc" if !self_closing && table_depth == 1 => {
                    current_cell.clear();
                    in_cell = true;
                }
                "p" if !self_closing => {
                    paragraph = Some(ParagraphState::default());
                }
                "pStyle" => {
                    if let (Some(p), Some(val)) = (&mut paragraph, xml_attr(attrs, "val")) {
                        if let Some(level) = heading_level(&val) {
                            p.heading = Some(level);
                        } else if val.to_ascii_lowercase().contains("list") {
                            p.list_item = true;
                        }
                    }
                }
                "numPr" => {
                    if let Some(p) = &mut paragraph {
                        if p.heading.is_none() {
                            p.list_item = true;
                        }
                    }
                }
                "r" if !self_closing => {
                    if let Some(p) = &mut paragraph {
                        p.flush_run();
                        p.in_run = true;
                        p.bold = false;
                        p.italic = false;
                        p.code = false;
                    }
                }
                "b" => {
                    if let Some(p) = &mut paragraph {
                        if p.in_run {
                            p.bold = xml_bool_attr(attrs);
                        }
                    }
                }
                "i" => {
                    if let Some(p) = &mut paragraph {
                        if p.in_run {
                            p.italic = xml_bool_attr(attrs);
                        }
                    }
                }
                "rFonts" => {
                    if let Some(p) = &mut paragraph {
                        if p.in_run {
                            let font = xml_attr(attrs, "ascii")
                                .or_else(|| xml_attr(attrs, "hAnsi"))
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if font.contains("mono")
                                || font.contains("courier")
                                || font.contains("consolas")
                                || font.contains("menlo")
                            {
                                p.code = true;
                            }
                        }
                    }
                }
                "t" if !self_closing => {
                    if let Some(p) = &mut paragraph {
                        p.in_text = true;
                    }
                }
                "tab" => {
                    if let Some(p) = &mut paragraph {
                        p.run_text.push_str("    ");
                    }
                }
                "br" | "cr" => {
                    if let Some(p) = &mut paragraph {
                        p.flush_run();
                        if in_cell {
                            p.text.push(' ');
                        } else {
                            p.text.push('\n');
                        }
                    }
                }
                _ => {}
            }
        } else {
            let next = xml[pos..].find('<').map_or(bytes.len(), |i| pos + i);
            if let Some(p) = &mut paragraph {
                if p.in_text {
                    decode_xml_entities(&xml[pos..next], &mut p.run_text);
                }
            }
            pos = next;
        }
    }

    blocks.join("\n\n")
}

// ---------- Diff-preserving Markdown -> OOXML patcher ----------

struct BodyNode<'a> {
    name: &'a str,
    raw: &'a str,
    markdown: Option<String>,
}

fn find_body_range(xml: &str) -> Option<(usize, usize)> {
    let open = xml.find("<w:body")?;
    let open_end = open + xml[open..].find('>')? + 1;
    let close = xml.rfind("</w:body>")?;
    (open_end <= close).then_some((open_end, close))
}

fn split_top_level_elements(body: &str) -> Vec<BodyNode<'_>> {
    let mut nodes = Vec::new();
    let bytes = body.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] != b'<' {
            break;
        }
        let start = pos;
        let Some(rel_end) = body[pos..].find('>') else {
            break;
        };
        let tag = &body[pos + 1..pos + rel_end];
        pos += rel_end + 1;
        if tag.starts_with('?') || tag.starts_with('!') || tag.ends_with('/') {
            let inner = tag.trim_end_matches('/').trim();
            let raw_name = inner.split_ascii_whitespace().next().unwrap_or("");
            let name = raw_name.rsplit(':').next().unwrap_or(raw_name);
            nodes.push(BodyNode {
                name,
                raw: &body[start..pos],
                markdown: None,
            });
            continue;
        }
        let raw_name = tag.split_ascii_whitespace().next().unwrap_or("");
        let name = raw_name.rsplit(':').next().unwrap_or(raw_name);
        let mut depth = 1usize;
        while pos < bytes.len() && depth > 0 {
            let Some(next_lt) = body[pos..].find('<') else {
                pos = bytes.len();
                break;
            };
            pos += next_lt;
            let Some(next_gt) = body[pos..].find('>') else {
                pos = bytes.len();
                break;
            };
            let inner_tag = &body[pos + 1..pos + next_gt];
            pos += next_gt + 1;
            if inner_tag.starts_with('?') || inner_tag.starts_with('!') || inner_tag.ends_with('/')
            {
                continue;
            }
            if let Some(closing) = inner_tag.strip_prefix('/') {
                let close_raw = closing.trim();
                let close_name = close_raw.rsplit(':').next().unwrap_or(close_raw);
                if close_name == name {
                    depth -= 1;
                }
            } else {
                let open_raw = inner_tag.split_ascii_whitespace().next().unwrap_or("");
                let open_name = open_raw.rsplit(':').next().unwrap_or(open_raw);
                if open_name == name {
                    depth += 1;
                }
            }
        }
        let raw = &body[start..pos];
        let markdown = if matches!(name, "p" | "tbl") {
            let extracted = document_xml_to_markdown(raw);
            (!extracted.trim().is_empty()).then_some(extracted)
        } else {
            None
        };
        nodes.push(BodyNode {
            name,
            raw,
            markdown,
        });
    }
    nodes
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MdBlock {
    Heading { level: u8, text: String },
    ListItem { text: String },
    Table { rows: Vec<Vec<String>> },
    Paragraph { text: String },
}

fn parse_markdown_blocks(markdown: &str) -> Vec<(String, MdBlock)> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = markdown.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        // Markdown table
        if trimmed.starts_with('|')
            && i + 1 < lines.len()
            && is_table_separator(lines[i + 1].trim())
        {
            let mut rows = vec![split_table_row(trimmed)];
            i += 2;
            while i < lines.len() && lines[i].trim().starts_with('|') {
                rows.push(split_table_row(lines[i].trim()));
                i += 1;
            }
            let raw = format_markdown_table(&rows);
            blocks.push((raw, MdBlock::Table { rows }));
            continue;
        }
        // ATX Heading
        if let Some((level, rest)) = parse_heading_line(trimmed) {
            let raw = format!("{} {rest}", "#".repeat(usize::from(level)));
            blocks.push((
                raw,
                MdBlock::Heading {
                    level,
                    text: rest.to_owned(),
                },
            ));
            i += 1;
            continue;
        }
        // Bullet list item
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let rest = rest.trim();
            let raw = format!("- {rest}");
            blocks.push((
                raw,
                MdBlock::ListItem {
                    text: rest.to_owned(),
                },
            ));
            i += 1;
            continue;
        }
        // Paragraph (group consecutive plain lines until blank line or block starter)
        let mut para_lines = vec![trimmed];
        i += 1;
        while i < lines.len() {
            let next = lines[i].trim();
            if next.is_empty()
                || parse_heading_line(next).is_some()
                || next.starts_with("- ")
                || next.starts_with("* ")
                || (next.starts_with('|')
                    && i + 1 < lines.len()
                    && is_table_separator(lines[i + 1].trim()))
            {
                break;
            }
            para_lines.push(next);
            i += 1;
        }
        let text = para_lines.join("\n");
        blocks.push((text.clone(), MdBlock::Paragraph { text }));
    }
    blocks
}

fn parse_heading_line(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = line[hashes..].strip_prefix(' ')?.trim();
    (!rest.is_empty()).then_some((hashes as u8, rest))
}

fn is_table_separator(line: &str) -> bool {
    let inner = line.trim_matches('|').trim();
    !inner.is_empty()
        && inner.split('|').all(|cell| {
            let c = cell.trim();
            !c.is_empty() && c.bytes().all(|b| matches!(b, b'-' | b':' | b' '))
        })
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim().trim_start_matches('|').trim_end_matches('|');
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            cells.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    cells.push(current.trim().to_owned());
    cells
}

/// Computes exact-match LCS anchors between original text-bearing blocks and edited blocks.
/// Bounded to O(N*M) for modest block counts; falls back to greedy forward match on huge docs.
fn align_unchanged(orig: &[&str], edited: &[&str]) -> Vec<(usize, usize)> {
    let (n, m) = (orig.len(), edited.len());
    if n == 0 || m == 0 {
        return Vec::new();
    }
    if n.saturating_mul(m) > 250_000 {
        let mut anchors = Vec::new();
        let mut j = 0;
        for (i, &o) in orig.iter().enumerate() {
            if let Some(rel) = edited[j..].iter().position(|&e| e == o) {
                anchors.push((i, j + rel));
                j += rel + 1;
            }
        }
        return anchors;
    }
    let cols = m + 1;
    let mut dp = vec![0u32; (n + 1) * cols];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * cols + j] = if orig[i] == edited[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }
    let mut anchors = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if orig[i] == edited[j] {
            anchors.push((i, j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors
}

fn patch_document_xml(original_xml: &str, markdown: &str) -> io::Result<String> {
    let Some((body_start, body_end)) = find_body_range(original_xml) else {
        return Err(io::Error::other("DOCX document.xml is missing <w:body>"));
    };
    let nodes = split_top_level_elements(&original_xml[body_start..body_end]);
    let edited = parse_markdown_blocks(markdown);

    let mut sect_pr = Vec::new();
    let mut text_nodes: Vec<(usize, &BodyNode<'_>, &str)> = Vec::new();
    for (idx, node) in nodes.iter().enumerate() {
        if node.name == "sectPr" {
            sect_pr.push(node.raw);
        } else if let Some(md) = node.markdown.as_deref() {
            text_nodes.push((idx, node, md));
        }
    }

    let orig_keys: Vec<&str> = text_nodes.iter().map(|(_, _, md)| *md).collect();
    let edit_keys: Vec<&str> = edited.iter().map(|(raw, _)| raw.as_str()).collect();
    let anchors = align_unchanged(&orig_keys, &edit_keys);

    let mut out = String::with_capacity(original_xml.len() + markdown.len());
    out.push_str(&original_xml[..body_start]);

    // Helper to preserve non-text nodes (such as image-only <w:p><w:drawing>...) between node indices.
    let emit_preserved_non_text = |out: &mut String, from: usize, to: usize| {
        for node in &nodes[from..to] {
            if node.name != "sectPr" && node.markdown.is_none() {
                out.push_str(node.raw);
            }
        }
    };

    let mut prev_node_idx = 0usize;
    let mut prev_orig = 0usize;
    let mut prev_edit = 0usize;

    let mut all_anchors = anchors;
    all_anchors.push((text_nodes.len(), edited.len()));

    for (orig_anchor, edit_anchor) in all_anchors {
        let gap_orig = &text_nodes[prev_orig..orig_anchor];
        let gap_edit = &edited[prev_edit..edit_anchor];
        let end_node_idx = if orig_anchor < text_nodes.len() {
            text_nodes[orig_anchor].0
        } else {
            nodes.len()
        };

        // Emit any non-text elements (e.g. embedded drawings/page breaks) that lived before/inside this gap.
        let paired = gap_orig.len().min(gap_edit.len());
        let mut cursor_node = prev_node_idx;
        for k in 0..paired {
            let (node_idx, orig_node, _) = gap_orig[k];
            emit_preserved_non_text(&mut out, cursor_node, node_idx);
            cursor_node = node_idx + 1;
            out.push_str(&render_patched_block(orig_node, &gap_edit[k].1));
        }
        for (_, block) in &gap_edit[paired..] {
            out.push_str(&render_new_block(block));
        }
        emit_preserved_non_text(&mut out, cursor_node, end_node_idx);

        if orig_anchor < text_nodes.len() {
            // Unchanged block: copy exact original OOXML verbatim!
            out.push_str(text_nodes[orig_anchor].1.raw);
            prev_node_idx = text_nodes[orig_anchor].0 + 1;
            prev_orig = orig_anchor + 1;
            prev_edit = edit_anchor + 1;
        }
    }

    for sect in sect_pr {
        out.push_str(sect);
    }
    out.push_str(&original_xml[body_end..]);
    Ok(out)
}

fn extract_child_element<'a>(xml: &'a str, child_name: &str) -> Option<&'a str> {
    let open = format!("<{child_name}");
    let close = format!("</{child_name}>");
    let start = xml.find(&open)?;
    let after = start + open.len();
    let next_byte = xml.as_bytes().get(after).copied()?;
    if next_byte != b'>' && next_byte != b'/' && !next_byte.is_ascii_whitespace() {
        return None;
    }
    let tag_end = start + xml[start..].find('>')? + 1;
    if xml[start..tag_end].ends_with("/>") {
        return Some(&xml[start..tag_end]);
    }
    let end = tag_end + xml[tag_end..].find(&close)? + close.len();
    Some(&xml[start..end])
}

fn extract_media_runs(paragraph_xml: &str) -> Vec<&str> {
    let mut runs = Vec::new();
    let mut pos = 0;
    while let Some(rel) = paragraph_xml[pos..].find("<w:r") {
        let start = pos + rel;
        let next = paragraph_xml.as_bytes().get(start + 4).copied();
        if !matches!(next, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
            pos = start + 4;
            continue;
        }
        let Some(end_rel) = paragraph_xml[start..].find("</w:r>") else {
            break;
        };
        let end = start + end_rel + 6;
        let run = &paragraph_xml[start..end];
        if run.contains("<w:drawing") || run.contains("<w:pict") {
            runs.push(run);
        }
        pos = end;
    }
    runs
}

fn render_patched_block(orig: &BodyNode<'_>, block: &MdBlock) -> String {
    match (orig.name, block) {
        (
            "p",
            MdBlock::Paragraph { text }
            | MdBlock::Heading { text, .. }
            | MdBlock::ListItem { text },
        ) => {
            let ppr = extract_child_element(orig.raw, "w:pPr")
                .map(|existing| update_ppr_for_block(existing, block))
                .unwrap_or_else(|| default_ppr_for_block(block));
            let media = extract_media_runs(orig.raw);
            let mut xml = String::from("<w:p>");
            xml.push_str(&ppr);
            xml.push_str(&render_inline_runs(text));
            for m in media {
                xml.push_str(m);
            }
            xml.push_str("</w:p>");
            xml
        }
        ("tbl", MdBlock::Table { rows }) => {
            let tbl_pr = extract_child_element(orig.raw, "w:tblPr")
                .map(str::to_owned)
                .unwrap_or_else(default_tbl_pr);
            render_table_xml(&tbl_pr, rows)
        }
        _ => render_new_block(block),
    }
}

fn update_ppr_for_block(existing_ppr: &str, block: &MdBlock) -> String {
    let desired_style = match block {
        MdBlock::Heading { level, .. } => Some(format!("Heading{}", (*level).clamp(1, 6))),
        MdBlock::ListItem { .. } => Some("ListParagraph".into()),
        _ => None,
    };
    let Some(style) = desired_style else {
        return existing_ppr.to_owned();
    };
    if let Some(old_style) = extract_child_element(existing_ppr, "w:pStyle") {
        let replacement = format!(r#"<w:pStyle w:val="{style}"/>"#);
        existing_ppr.replacen(old_style, &replacement, 1)
    } else if let Some(insert_at) = existing_ppr.find('>') {
        let mut out = String::with_capacity(existing_ppr.len() + 32);
        out.push_str(&existing_ppr[..=insert_at]);
        out.push_str(&format!(r#"<w:pStyle w:val="{style}"/>"#));
        out.push_str(&existing_ppr[insert_at + 1..]);
        out
    } else {
        existing_ppr.to_owned()
    }
}

fn default_ppr_for_block(block: &MdBlock) -> String {
    match block {
        MdBlock::Heading { level, .. } => {
            format!(
                r#"<w:pPr><w:pStyle w:val="Heading{}"/></w:pPr>"#,
                (*level).clamp(1, 6)
            )
        }
        MdBlock::ListItem { .. } => {
            r#"<w:pPr><w:pStyle w:val="ListParagraph"/><w:ind w:left="360"/></w:pPr>"#.into()
        }
        _ => String::new(),
    }
}

fn default_tbl_pr() -> String {
    concat!(
        r#"<w:tblPr><w:tblW w:w="0" w:type="auto"/><w:tblBorders>"#,
        r#"<w:top w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#,
        r#"<w:left w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#,
        r#"<w:bottom w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#,
        r#"<w:right w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#,
        r#"<w:insideH w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#,
        r#"<w:insideV w:val="single" w:sz="4" w:space="0" w:color="auto"/>"#,
        r#"</w:tblBorders></w:tblPr>"#
    )
    .into()
}

fn render_new_block(block: &MdBlock) -> String {
    match block {
        MdBlock::Heading { level, text } => {
            let mut xml = format!(
                r#"<w:p><w:pPr><w:pStyle w:val="Heading{}"/></w:pPr>"#,
                (*level).clamp(1, 6)
            );
            xml.push_str(&render_inline_runs(text));
            xml.push_str("</w:p>");
            xml
        }
        MdBlock::ListItem { text } => {
            let mut xml = String::from(
                r#"<w:p><w:pPr><w:pStyle w:val="ListParagraph"/><w:ind w:left="360"/></w:pPr><w:r><w:t xml:space="preserve">• </w:t></w:r>"#,
            );
            xml.push_str(&render_inline_runs(text));
            xml.push_str("</w:p>");
            xml
        }
        MdBlock::Paragraph { text } => {
            let mut xml = String::from("<w:p>");
            xml.push_str(&render_inline_runs(text));
            xml.push_str("</w:p>");
            xml
        }
        MdBlock::Table { rows } => render_table_xml(&default_tbl_pr(), rows),
    }
}

fn render_table_xml(tbl_pr: &str, rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut xml = String::from("<w:tbl>");
    xml.push_str(tbl_pr);
    for (row_idx, row) in rows.iter().enumerate() {
        xml.push_str("<w:tr>");
        for c in 0..cols {
            let cell = row.get(c).map_or("", String::as_str);
            xml.push_str("<w:tc><w:p>");
            if row_idx == 0 {
                xml.push_str(&render_inline_runs_with_base(cell, true));
            } else {
                xml.push_str(&render_inline_runs(cell));
            }
            xml.push_str("</w:p></w:tc>");
        }
        xml.push_str("</w:tr>");
    }
    xml.push_str("</w:tbl>");
    xml
}

fn render_inline_runs(text: &str) -> String {
    render_inline_runs_with_base(text, false)
}

fn render_inline_runs_with_base(text: &str, base_bold: bool) -> String {
    let mut out = String::new();
    for (line_idx, line) in text.split('\n').enumerate() {
        if line_idx > 0 {
            out.push_str("<w:r><w:br/></w:r>");
        }
        let mut rest = line;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix("***") {
                if let Some(end) = after.find("***").filter(|&i| i > 0) {
                    push_xml_run(&mut out, &after[..end], true, true, false);
                    rest = &after[end + 3..];
                    continue;
                }
            }
            if let Some(after) = rest.strip_prefix("**") {
                if let Some(end) = after.find("**").filter(|&i| i > 0) {
                    push_xml_run(&mut out, &after[..end], true, false, false);
                    rest = &after[end + 2..];
                    continue;
                }
            }
            if let Some(after) = rest.strip_prefix('*') {
                if let Some(end) = after.find('*').filter(|&i| i > 0) {
                    push_xml_run(&mut out, &after[..end], base_bold, true, false);
                    rest = &after[end + 1..];
                    continue;
                }
            }
            if let Some(after) = rest.strip_prefix('`') {
                if let Some(end) = after.find('`').filter(|&i| i > 0) {
                    push_xml_run(&mut out, &after[..end], base_bold, false, true);
                    rest = &after[end + 1..];
                    continue;
                }
            }
            let next_special = rest[1..].find(['*', '`']).map_or(rest.len(), |i| i + 1);
            push_xml_run(&mut out, &rest[..next_special], base_bold, false, false);
            rest = &rest[next_special..];
        }
    }
    out
}

fn push_xml_run(out: &mut String, text: &str, bold: bool, italic: bool, code: bool) {
    if text.is_empty() {
        return;
    }
    out.push_str("<w:r>");
    if bold || italic || code {
        out.push_str("<w:rPr>");
        if bold {
            out.push_str("<w:b/>");
        }
        if italic {
            out.push_str("<w:i/>");
        }
        if code {
            out.push_str(r#"<w:rFonts w:ascii="Consolas" w:hAnsi="Consolas"/>"#);
        }
        out.push_str("</w:rPr>");
    }
    out.push_str(r#"<w:t xml:space="preserve">"#);
    encode_xml_entities(text, out);
    out.push_str("</w:t></w:r>");
}

fn encode_xml_entities(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
}

fn format_markdown_table(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let mut lines = Vec::with_capacity(rows.len() + 1);
    for (idx, row) in rows.iter().enumerate() {
        let mut line = String::from("|");
        for c in 0..cols {
            let cell = row.get(c).map_or("", String::as_str).trim();
            line.push(' ');
            line.push_str(cell);
            line.push_str(" |");
        }
        lines.push(line);
        if idx == 0 {
            let mut sep = String::from("|");
            for _ in 0..cols {
                sep.push_str(" --- |");
            }
            lines.push(sep);
        }
    }
    lines.join("\n")
}

fn heading_level(style: &str) -> Option<u8> {
    let lower = style.trim().to_ascii_lowercase();
    if lower == "title" {
        return Some(1);
    }
    if lower == "subtitle" {
        return Some(2);
    }
    let rest = lower.strip_prefix("heading").map(str::trim)?;
    rest.parse::<u8>().ok().filter(|&n| (1..=6).contains(&n))
}

fn xml_bool_attr(attrs: &str) -> bool {
    match xml_attr(attrs, "val") {
        Some(val) => !matches!(val.to_ascii_lowercase().as_str(), "0" | "false" | "off"),
        None => true,
    }
}

fn xml_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'=' && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let attr_name = &attrs[start..pos];
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] != b'=' {
            continue;
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let quote = bytes[pos];
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        pos += 1;
        let val_start = pos;
        while pos < bytes.len() && bytes[pos] != quote {
            pos += 1;
        }
        let raw_val = &attrs[val_start..pos];
        if pos < bytes.len() {
            pos += 1;
        }
        let local = attr_name.rsplit(':').next().unwrap_or(attr_name);
        if local == name {
            let mut decoded = String::with_capacity(raw_val.len());
            decode_xml_entities(raw_val, &mut decoded);
            return Some(decoded);
        }
    }
    None
}

fn decode_xml_entities(input: &str, out: &mut String) {
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            out.push('&');
            out.push_str(rest);
            return;
        };
        let entity = &rest[..semi];
        rest = &rest[semi + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                if let Some(ch) = u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    out.push(ch);
                }
            }
            _ if entity.starts_with('#') => {
                if let Some(ch) = entity[1..].parse::<u32>().ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            _ => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
    }
    out.push_str(rest);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, content, deflate) in entries {
            let (method, compressed) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(content).unwrap();
                (8u16, enc.finish().unwrap())
            } else {
                (0u16, content.to_vec())
            };
            let crc = crc32_ieee(content);
            let local_offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&compressed);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(content.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        let count = entries.len() as u16;
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn extracts_stored_and_deflated_docx_entries() {
        let xml = br#"<w:document><w:body><w:p><w:r><w:t>Hello &amp; world</w:t></w:r></w:p></w:body></w:document>"#;
        for deflate in [false, true] {
            let zip = build_zip(&[("word/document.xml", xml, deflate)]);
            let extracted = read_zip_entry(&zip, "word/document.xml").unwrap();
            assert_eq!(extracted, xml);
        }
    }

    #[test]
    fn converts_headings_lists_styles_and_tables_to_markdown() {
        let xml = r#"
            <w:document>
              <w:body>
                <w:p>
                  <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
                  <w:r><w:t>Research Brief</w:t></w:r>
                </w:p>
                <w:p>
                  <w:r><w:rPr><w:b/></w:rPr><w:t>Key</w:t></w:r>
                  <w:r><w:t xml:space="preserve"> &amp; </w:t></w:r>
                  <w:r><w:rPr><w:i/></w:rPr><w:t>summary</w:t></w:r>
                </w:p>
                <w:p>
                  <w:pPr><w:numPr><w:ilvl w:val="0"/></w:numPr></w:pPr>
                  <w:r><w:t>First item</w:t></w:r>
                </w:p>
                <w:tbl>
                  <w:tr>
                    <w:tc><w:p><w:r><w:t>Metric</w:t></w:r></w:p></w:tc>
                    <w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc>
                  </w:tr>
                  <w:tr>
                    <w:tc><w:p><w:r><w:t>WER</w:t></w:r></w:p></w:tc>
                    <w:tc><w:p><w:r><w:t>3.2%</w:t></w:r></w:p></w:tc>
                  </w:tr>
                </w:tbl>
              </w:body>
            </w:document>
        "#;
        let md = document_xml_to_markdown(xml);
        assert!(md.contains("# Research Brief"), "{md}");
        assert!(md.contains("**Key** & *summary*"), "{md}");
        assert!(md.contains("- First item"), "{md}");
        assert!(
            md.contains("| Metric | Value |\n| --- | --- |\n| WER | 3.2% |"),
            "{md}"
        );
    }

    #[test]
    fn surgical_patch_preserves_untouched_blocks_media_sectpr_and_other_zip_entries() {
        let original_xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
            r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/><w:jc w:val="center"/></w:pPr><w:r><w:t>Title</w:t></w:r></w:p>"#,
            r#"<w:p><w:pPr><w:spacing w:after="240"/></w:pPr><w:r><w:t>Original body</w:t></w:r></w:p>"#,
            r#"<w:p><w:r><w:drawing><wp:inline/></w:drawing></w:r></w:p>"#,
            r#"<w:sectPr><w:pgSz w:w="12240" w:h="15840"/></w:sectPr>"#,
            r#"</w:body></w:document>"#
        );
        let styles = b"<w:styles>keep-verbatim</w:styles>";
        let zip = build_zip(&[
            ("word/styles.xml", styles, true),
            ("word/document.xml", original_xml.as_bytes(), true),
        ]);
        let edited_md = "# Title\n\nUpdated **body** with *edits*\n\n## Added Section";
        let patched_xml = patch_document_xml(original_xml, edited_md).unwrap();
        // Untouched Title paragraph keeps its exact centering XML.
        assert!(
            patched_xml.contains(r#"<w:jc w:val="center"/>"#),
            "{patched_xml}"
        );
        // Modified paragraph keeps its spacing property.
        assert!(
            patched_xml.contains(r#"<w:spacing w:after="240"/>"#),
            "{patched_xml}"
        );
        // Image-only paragraph and page setup are preserved verbatim.
        assert!(
            patched_xml.contains("<w:drawing><wp:inline/></w:drawing>"),
            "{patched_xml}"
        );
        assert!(
            patched_xml.contains(r#"<w:pgSz w:w="12240" w:h="15840"/>"#),
            "{patched_xml}"
        );

        let rewritten =
            rewrite_zip_entry(&zip, "word/document.xml", patched_xml.as_bytes()).unwrap();
        assert_eq!(
            read_zip_entry(&rewritten, "word/styles.xml").unwrap(),
            styles
        );
        let roundtrip_xml =
            String::from_utf8(read_zip_entry(&rewritten, "word/document.xml").unwrap()).unwrap();
        let re_extracted = document_xml_to_markdown(&roundtrip_xml);
        assert!(re_extracted.contains("# Title"), "{re_extracted}");
        assert!(
            re_extracted.contains("Updated **body** with *edits*"),
            "{re_extracted}"
        );
        assert!(re_extracted.contains("## Added Section"), "{re_extracted}");
    }
}
