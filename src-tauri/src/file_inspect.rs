//! Read-only multi-format file inspection, text extraction, native macOS
//! Vision OCR / PDFKit extraction, and deterministic key-signal extraction.
//!
//! Strictly **read-only**: never renames, moves, modifies, or writes back to
//! any user-provided file or directory.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use regex::Regex;
use serde::Serialize;

const MAX_EXTRACTED_CHARS: usize = 16_000;
const MAX_RAW_TEXT_BYTES: usize = 64 * 1024;
const MAX_PDF_PAGES: usize = 40;
const MAX_PPTX_SLIDES: usize = 40;
const MAX_XLSX_SHEETS: usize = 4;
const MAX_XLSX_ROWS: usize = 45;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInspection {
    pub path: String,
    pub name: String,
    pub extension: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub is_image: bool,
    pub image_mime: String,
    pub image_data_url: String,
    pub kind_label: String,
    pub key_facts: Vec<String>,
    pub extracted_text: String,
}

fn next_temp_file(prefix: &str, ext: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "asumi-{prefix}-{}-{seq}.{ext}",
        std::process::id()
    ))
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            return (out, true);
        }
        out.push(ch);
    }
    (out, false)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Native macOS Vision OCR & PDFKit Extractors (zero Python / zero pyobjc)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
#[link(name = "Vision", kind = "framework")]
extern "C" {}

#[cfg(target_os = "macos")]
#[link(name = "PDFKit", kind = "framework")]
extern "C" {}

/// Perform offline macOS Vision OCR (`VNRecognizeTextRequest`, Accurate level,
/// supporting Simplified/Traditional Chinese, Japanese, and English) on any image.
#[cfg(target_os = "macos")]
pub fn vision_ocr_image(path: &Path) -> Option<String> {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::NSString;

    if !path.is_file() {
        return None;
    }
    let path_str = path.to_str()?;

    autoreleasepool(|_| unsafe {
        let nsurl_cls: *const AnyClass = AnyClass::get(c"NSURL")?;
        let nsdict_cls: *const AnyClass = AnyClass::get(c"NSDictionary")?;
        let nsmutarr_cls: *const AnyClass = AnyClass::get(c"NSMutableArray")?;
        let handler_cls: *const AnyClass = AnyClass::get(c"VNImageRequestHandler")?;
        let req_cls: *const AnyClass = AnyClass::get(c"VNRecognizeTextRequest")?;

        let ns_path = NSString::from_str(path_str);
        let url: *mut AnyObject = msg_send![nsurl_cls, fileURLWithPath: &*ns_path];
        if url.is_null() {
            return None;
        }
        let empty_dict: *mut AnyObject = msg_send![nsdict_cls, dictionary];

        let handler_alloc: *mut AnyObject = msg_send![handler_cls, alloc];
        let handler: *mut AnyObject =
            msg_send![handler_alloc, initWithURL: url, options: empty_dict];
        if handler.is_null() {
            return None;
        }

        let req_alloc: *mut AnyObject = msg_send![req_cls, alloc];
        let req: *mut AnyObject = msg_send![req_alloc, init];
        if req.is_null() {
            let _: () = msg_send![handler, release];
            return None;
        }

        // 0 = VNRequestTextRecognitionLevelAccurate (required for CJK/Japanese on macOS Vision)
        let _: () = msg_send![req, setRecognitionLevel: 0isize];
        let _: () = msg_send![req, setUsesLanguageCorrection: Bool::YES];

        let langs: *mut AnyObject = msg_send![nsmutarr_cls, arrayWithCapacity: 4usize];
        if !langs.is_null() {
            for code in ["zh-Hans", "zh-Hant", "ja-JP", "en-US"] {
                let s = NSString::from_str(code);
                let _: () = msg_send![langs, addObject: &*s];
            }
            let _: () = msg_send![req, setRecognitionLanguages: langs];
        }

        let reqs: *mut AnyObject = msg_send![nsmutarr_cls, arrayWithCapacity: 1usize];
        let _: () = msg_send![reqs, addObject: req];
        let ok: Bool = msg_send![
            handler,
            performRequests: reqs,
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];

        let mut lines: Vec<String> = Vec::new();
        if ok.as_bool() {
            let results: *mut AnyObject = msg_send![req, results];
            if !results.is_null() {
                let count: usize = msg_send![results, count];
                for i in 0..count {
                    let obs: *mut AnyObject = msg_send![results, objectAtIndex: i];
                    if obs.is_null() {
                        continue;
                    }
                    let cands: *mut AnyObject = msg_send![obs, topCandidates: 1usize];
                    if cands.is_null() {
                        continue;
                    }
                    let cand: *mut AnyObject = msg_send![cands, firstObject];
                    if cand.is_null() {
                        continue;
                    }
                    let text_ptr: *const NSString = msg_send![cand, string];
                    if !text_ptr.is_null() {
                        let line = (*text_ptr).to_string();
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            lines.push(trimmed.to_string());
                        }
                    }
                }
            }
        }

        let _: () = msg_send![req, release];
        let _: () = msg_send![handler, release];

        let joined = lines.join("\n");
        if joined.trim().is_empty() {
            None
        } else {
            let (bounded, _) = truncate_chars(&joined, 12_000);
            Some(bounded)
        }
    })
}

#[cfg(target_os = "windows")]
pub fn vision_ocr_image(path: &Path) -> Option<String> {
    // Windows 10/11 built-in WinRT OCR (`Windows.Media.Ocr.OcrEngine`) via PowerShell.
    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
try {
    Add-Type -AssemblyName System.Runtime.WindowsRuntime
    $null = [Windows.Storage.StorageFile, Windows.Storage, ContentType=WindowsRuntime]
    $null = [Windows.Graphics.Imaging.BitmapDecoder, Windows.Graphics.Imaging, ContentType=WindowsRuntime]
    $null = [Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType=WindowsRuntime]
    $asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
        $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
    })[0]
    function Await($op, $resType) {
        $task = $asTaskGeneric.MakeGenericMethod($resType).Invoke($null, @($op))
        $task.Wait() | Out-Null
        return $task.Result
    }
    $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
    if ($null -eq $engine) { exit 0 }
    $file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($env:ASUMI_OCR_PATH)) ([Windows.Storage.StorageFile])
    $stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
    $decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
    $bitmap = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
    $result = Await ($engine.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
    if ($result -and $result.Lines) {
        ($result.Lines | ForEach-Object { $_.Text }) -join "`n"
    }
} catch {}
"#;
    let out = crate::paths::powershell_command()
        .args(["-Command", script])
        .env("ASUMI_OCR_PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        let (bounded, _) = truncate_chars(&text, 8_000);
        Some(bounded)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn vision_ocr_image(_path: &Path) -> Option<String> {
    None
}

/// Extract text from a PDF via macOS `PDFKit`. If the PDF appears scanned
/// (almost no selectable text), falls back to rendering page 1 via `sips`
/// and running native `Vision` OCR.
#[cfg(target_os = "macos")]
fn extract_pdf(path: &Path) -> Option<(usize, String, bool)> {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;

    let path_str = path.to_str()?;
    let (page_count, mut text) = autoreleasepool(|_| unsafe {
        let nsurl_cls: *const AnyClass = AnyClass::get(c"NSURL")?;
        let pdf_cls: *const AnyClass = AnyClass::get(c"PDFDocument")?;

        let ns_path = NSString::from_str(path_str);
        let url: *mut AnyObject = msg_send![nsurl_cls, fileURLWithPath: &*ns_path];
        if url.is_null() {
            return None;
        }
        let doc_alloc: *mut AnyObject = msg_send![pdf_cls, alloc];
        let doc: *mut AnyObject = msg_send![doc_alloc, initWithURL: url];
        if doc.is_null() {
            return None;
        }

        let total_pages: usize = msg_send![doc, pageCount];
        let mut out = String::new();
        let limit = total_pages.min(MAX_PDF_PAGES);
        for i in 0..limit {
            let page: *mut AnyObject = msg_send![doc, pageAtIndex: i];
            if page.is_null() {
                continue;
            }
            let page_str: *const NSString = msg_send![page, string];
            if !page_str.is_null() {
                let s = (*page_str).to_string();
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if total_pages > 1 {
                        out.push_str(&format!("[第 {} 页]\n", i + 1));
                    }
                    out.push_str(trimmed);
                    out.push_str("\n\n");
                    if out.chars().count() >= MAX_EXTRACTED_CHARS {
                        break;
                    }
                }
            }
        }
        let _: () = msg_send![doc, release];
        Some((total_pages, out))
    })?;

    let non_ws_chars = text.chars().filter(|c| !c.is_whitespace()).count();
    let mut used_ocr = false;
    if page_count > 0 && non_ws_chars < 24 {
        // Scanned/image PDF: render page 1 to a temp PNG and run Vision OCR.
        let tmp_png = next_temp_file("pdf-ocr", "png");
        let ok = Command::new("/usr/bin/sips")
            .args(["-s", "format", "png"])
            .arg(path)
            .arg("--out")
            .arg(&tmp_png)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && tmp_png.is_file() {
            if let Some(ocr) = vision_ocr_image(&tmp_png) {
                text = format!("[扫描件第 1 页 OCR 识别]\n{ocr}");
                used_ocr = true;
            }
        }
        let _ = std::fs::remove_file(&tmp_png);
    }

    Some((page_count, text.trim().to_string(), used_ocr))
}

#[cfg(not(target_os = "macos"))]
fn extract_pdf(path: &Path) -> Option<(usize, String, bool)> {
    // Best-effort Poppler/TeX Live `pdftotext` when installed on PATH.
    let mut cmd = Command::new("pdftotext");
    cmd.args(["-enc", "UTF-8"])
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::paths::hide_console_window(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pages = raw.matches('\u{000C}').count().max(1);
    Some((pages, trimmed.replace('\u{000C}', "\n\n"), false))
}

// ─────────────────────────────────────────────────────────────────────────────
// Office / Rich Document / Archive / Media / Text Extractors
// ─────────────────────────────────────────────────────────────────────────────

fn parse_docx_or_odt_xml(xml: &str) -> String {
    let mut reader = Reader::from_str(xml);
    let mut lines: Vec<String> = Vec::new();
    let mut current_para = String::new();
    let mut in_text = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "t" || name == "span" {
                    in_text = true;
                } else if name == "p" || name == "h" {
                    current_para.clear();
                    // ODT `<text:p>` can hold direct text nodes without `<t>` wrapper.
                    in_text = true;
                }
            }
            Ok(Event::Text(t)) => {
                if in_text {
                    if let Ok(s) = t.xml_content() {
                        current_para.push_str(&s);
                    } else {
                        current_para.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "t" {
                    in_text = false;
                } else if name == "p" || name == "h" {
                    let trimmed = current_para.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_string());
                    }
                    current_para.clear();
                    in_text = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    lines.join("\n")
}

fn read_zip_entry_string(archive: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<String> {
    let mut file = archive.by_name(name).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn extract_rich_doc_pure_rust(path: &Path) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "docx" => {
            let file = std::fs::File::open(path).ok()?;
            let mut archive = zip::ZipArchive::new(file).ok()?;
            let xml = read_zip_entry_string(&mut archive, "word/document.xml")?;
            let text = parse_docx_or_odt_xml(&xml);
            if text.trim().is_empty() { None } else { Some(text) }
        }
        "odt" => {
            let file = std::fs::File::open(path).ok()?;
            let mut archive = zip::ZipArchive::new(file).ok()?;
            let xml = read_zip_entry_string(&mut archive, "content.xml")?;
            let text = parse_docx_or_odt_xml(&xml);
            if text.trim().is_empty() { None } else { Some(text) }
        }
        "html" | "htm" => {
            let raw = read_text_with_charset_fallback(path, MAX_RAW_TEXT_BYTES)?;
            let doc = dom_query::Document::from(raw);
            let text = doc.text().to_string();
            let cleaned: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned.join("\n"))
            }
        }
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn extract_via_textutil(path: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/textutil")
        .args(["-convert", "txt", "-stdout"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok();
    if let Some(out) = out {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    extract_rich_doc_pure_rust(path)
}

#[cfg(not(target_os = "macos"))]
fn extract_via_textutil(path: &Path) -> Option<String> {
    extract_rich_doc_pure_rust(path)
}

fn parse_pptx_slide_xml(xml: &str) -> String {
    let mut reader = Reader::from_str(xml);
    let mut lines: Vec<String> = Vec::new();
    let mut current_para = String::new();
    let mut in_text = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "t" {
                    in_text = true;
                } else if name == "p" {
                    current_para.clear();
                }
            }
            Ok(Event::Text(t)) => {
                if in_text {
                    if let Ok(s) = t.xml_content() {
                        current_para.push_str(&s);
                    } else {
                        current_para.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "t" {
                    in_text = false;
                } else if name == "p" {
                    let trimmed = current_para.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_string());
                    }
                    current_para.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    lines.join("\n")
}

fn extract_pptx(path: &Path) -> Option<(usize, String)> {
    let file = std::fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut slides: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().trim();
            if let Some(rest) = name.strip_prefix("ppt/slides/slide") {
                if let Some(num_str) = rest.strip_suffix(".xml") {
                    if let Ok(num) = num_str.parse::<u32>() {
                        slides.push((num, name.to_string()));
                    }
                }
            }
        }
    }
    if slides.is_empty() {
        return None;
    }
    slides.sort_by_key(|(n, _)| *n);
    let total = slides.len();
    let mut out = String::new();
    for (num, entry) in slides.into_iter().take(MAX_PPTX_SLIDES) {
        let Some(xml) = read_zip_entry_string(&mut archive, &entry) else {
            continue;
        };
        let text = parse_pptx_slide_xml(&xml);
        if !text.is_empty() {
            out.push_str(&format!("[幻灯片 {num}]\n{text}\n\n"));
            if out.chars().count() >= MAX_EXTRACTED_CHARS {
                break;
            }
        }
    }
    Some((total, out.trim().to_string()))
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut strings: Vec<String> = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut cur = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "si" {
                    in_si = true;
                    cur.clear();
                } else if in_si && name == "t" {
                    in_t = true;
                }
            }
            Ok(Event::Text(t)) => {
                if in_si && in_t {
                    if let Ok(s) = t.xml_content() {
                        cur.push_str(&s);
                    } else {
                        cur.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "t" {
                    in_t = false;
                } else if name == "si" {
                    in_si = false;
                    strings.push(cur.trim().to_string());
                    cur.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    strings
}

fn parse_xlsx_sheet_xml(xml: &str, shared: &[String], max_rows: usize) -> Vec<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cell_type = String::new();
    let mut in_val = false;
    let mut in_inline_t = false;
    let mut val_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                match name.as_str() {
                    "row" => cur_row.clear(),
                    "c" => {
                        cell_type.clear();
                        val_buf.clear();
                        for attr in e.attributes().flatten() {
                            if attr.key.local_name().as_ref() == b"t" {
                                cell_type = String::from_utf8_lossy(&attr.value).to_string();
                            }
                        }
                    }
                    "v" => in_val = true,
                    "t" => in_inline_t = true,
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if in_val || in_inline_t {
                    if let Ok(s) = t.xml_content() {
                        val_buf.push_str(&s);
                    } else {
                        val_buf.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                match name.as_str() {
                    "v" => in_val = false,
                    "t" => in_inline_t = false,
                    "c" => {
                        let resolved = if cell_type == "s" {
                            val_buf
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|idx| shared.get(idx))
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            val_buf.trim().to_string()
                        };
                        if !resolved.is_empty() {
                            cur_row.push(resolved);
                        }
                        val_buf.clear();
                    }
                    "row" => {
                        if !cur_row.is_empty() {
                            rows.push(std::mem::take(&mut cur_row));
                            if rows.len() >= max_rows {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    rows
}

fn extract_xlsx(path: &Path) -> Option<(usize, String)> {
    let file = std::fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut sheets: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().trim();
            if let Some(rest) = name.strip_prefix("xl/worksheets/sheet") {
                if let Some(num_str) = rest.strip_suffix(".xml") {
                    if let Ok(num) = num_str.parse::<u32>() {
                        sheets.push((num, name.to_string()));
                    }
                }
            }
        }
    }
    if sheets.is_empty() {
        return None;
    }
    sheets.sort_by_key(|(n, _)| *n);

    let shared = read_zip_entry_string(&mut archive, "xl/sharedStrings.xml")
        .map(|xml| parse_xlsx_shared_strings(&xml))
        .unwrap_or_default();

    let total = sheets.len();
    let mut out = String::new();
    for (num, entry) in sheets.into_iter().take(MAX_XLSX_SHEETS) {
        let Some(xml) = read_zip_entry_string(&mut archive, &entry) else {
            continue;
        };
        let rows = parse_xlsx_sheet_xml(&xml, &shared, MAX_XLSX_ROWS);
        if !rows.is_empty() {
            out.push_str(&format!("[工作表 {num}（展示前 {} 行）]\n", rows.len()));
            for row in rows {
                out.push_str(&row.join(" | "));
                out.push('\n');
            }
            out.push('\n');
        }
    }
    Some((total, out.trim().to_string()))
}

fn extract_archive_listing(path: &Path, ext: &str) -> Option<(usize, String, Vec<String>)> {
    let raw_list = if ext == "zip" {
        let file = std::fs::File::open(path).ok()?;
        let mut archive = zip::ZipArchive::new(file).ok()?;
        let mut names = Vec::with_capacity(archive.len());
        for i in 0..archive.len() {
            if let Ok(entry) = archive.by_index(i) {
                names.push(entry.name().to_string());
            }
        }
        names.join("\n")
    } else {
        let out = crate::paths::tar_command()
            .arg("-tf")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let entries: Vec<&str> = raw_list
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("__MACOSX/") && !l.ends_with(".DS_Store"))
        .collect();
    let total = entries.len();
    let mut ext_counts: BTreeMap<String, usize> = BTreeMap::new();
    for e in &entries {
        if e.ends_with('/') {
            continue;
        }
        let e_ext = Path::new(e)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{}", s.to_ascii_lowercase()))
            .unwrap_or_else(|| "无扩展名".to_string());
        *ext_counts.entry(e_ext).or_insert(0) += 1;
    }
    let mut top_exts: Vec<(String, usize)> = ext_counts.into_iter().collect();
    top_exts.sort_by(|a, b| b.1.cmp(&a.1));
    let mut facts = vec![format!("压缩包内共 {total} 项")];
    if !top_exts.is_empty() {
        let summary = top_exts
            .iter()
            .take(5)
            .map(|(k, v)| format!("{k} ×{v}"))
            .collect::<Vec<_>>()
            .join("、");
        facts.push(format!("主要文件类型：{summary}"));
    }
    let preview = entries.iter().take(60).copied().collect::<Vec<_>>().join("\n");
    Some((total, preview, facts))
}

#[cfg(target_os = "macos")]
fn extract_media_metadata(path: &Path) -> Vec<String> {
    let Ok(out) = Command::new("/usr/bin/mdls")
        .args([
            "-name",
            "kMDItemDurationSeconds",
            "-name",
            "kMDItemPixelWidth",
            "-name",
            "kMDItemPixelHeight",
            "-name",
            "kMDItemTitle",
            "-name",
            "kMDItemAlbum",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut facts = Vec::new();
    let mut w = String::new();
    let mut h = String::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"');
        if val == "(null)" || val.is_empty() {
            continue;
        }
        match key {
            "kMDItemDurationSeconds" => {
                if let Ok(sec) = val.parse::<f64>() {
                    let total = sec.round() as u64;
                    facts.push(format!("时长：{}:{:02}", total / 60, total % 60));
                }
            }
            "kMDItemPixelWidth" => w = val.to_string(),
            "kMDItemPixelHeight" => h = val.to_string(),
            "kMDItemTitle" => facts.push(format!("标题：{val}")),
            "kMDItemAlbum" => facts.push(format!("专辑：{val}")),
            _ => {}
        }
    }
    if !w.is_empty() && !h.is_empty() {
        facts.push(format!("分辨率：{w}×{h}"));
    }
    facts
}

#[cfg(not(target_os = "macos"))]
fn extract_media_metadata(_path: &Path) -> Vec<String> {
    Vec::new()
}

fn read_text_with_charset_fallback(path: &Path, max_bytes: usize) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let slice = &bytes[..bytes.len().min(max_bytes)];
    if slice.is_empty() {
        return Some(String::new());
    }
    if let Ok(utf8) = std::str::from_utf8(slice) {
        return Some(utf8.to_string());
    }
    // Reject obvious binary files containing NUL bytes.
    if slice.contains(&0) {
        return None;
    }
    let (decoded, _, _) = encoding_rs::GB18030.decode(slice);
    let s = decoded.into_owned();
    if !s.trim().is_empty() {
        return Some(s);
    }
    None
}

#[cfg(target_os = "macos")]
fn prepare_image_payload(path: &Path, ext: &str) -> (String, String, Option<(u32, u32)>) {
    let mut dims: Option<(u32, u32)> = None;
    if let Ok(out) = Command::new("/usr/bin/sips")
        .args(["-g", "pixelWidth", "-g", "pixelHeight"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        let txt = String::from_utf8_lossy(&out.stdout);
        let mut pw = None;
        let mut ph = None;
        for line in txt.lines() {
            if let Some(v) = line.trim().strip_prefix("pixelWidth:") {
                pw = v.trim().parse::<u32>().ok();
            } else if let Some(v) = line.trim().strip_prefix("pixelHeight:") {
                ph = v.trim().parse::<u32>().ok();
            }
        }
        if let (Some(w), Some(h)) = (pw, ph) {
            dims = Some((w, h));
        }
    }

    // Normalize HEIC/TIFF/BMP or oversized images (> 1.5 MB) to a compact JPEG for fast LLM vision.
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let needs_convert = matches!(ext, "heic" | "heif" | "tiff" | "tif" | "bmp")
        || size > 1_500_000;
    if needs_convert {
        let tmp_jpg = next_temp_file("img-norm", "jpg");
        let ok = Command::new("/usr/bin/sips")
            .args(["-Z", "1440", "-s", "format", "jpeg", "-s", "formatOptions", "78"])
            .arg(path)
            .arg("--out")
            .arg(&tmp_jpg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && tmp_jpg.is_file() {
            if let Ok(bytes) = std::fs::read(&tmp_jpg) {
                let _ = std::fs::remove_file(&tmp_jpg);
                return (
                    "image/jpeg".to_string(),
                    format!("data:image/jpeg;base64,{}", encode_base64(&bytes)),
                    dims,
                );
            }
        }
        let _ = std::fs::remove_file(&tmp_jpg);
    }

    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() <= 4 * 1024 * 1024 {
            let mime = match ext {
                "jpg" | "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                "gif" => "image/gif",
                _ => "image/png",
            };
            return (
                mime.to_string(),
                format!("data:{mime};base64,{}", encode_base64(&bytes)),
                dims,
            );
        }
    }
    (String::new(), String::new(), dims)
}

#[cfg(not(target_os = "macos"))]
fn prepare_image_payload(path: &Path, ext: &str) -> (String, String, Option<(u32, u32)>) {
    let mut dims: Option<(u32, u32)> = None;
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if let Ok(img) = image::open(path) {
        dims = Some((img.width(), img.height()));
        let needs_convert =
            matches!(ext, "tiff" | "tif" | "bmp") || size > 1_500_000 || img.width() > 1568 || img.height() > 1568;
        if needs_convert {
            let resized = if img.width() > 1440 || img.height() > 1440 {
                img.thumbnail(1440, 1440)
            } else {
                img
            };
            let mut buf = Vec::new();
            let mut cursor = std::io::Cursor::new(&mut buf);
            if resized
                .to_rgb8()
                .write_to(&mut cursor, image::ImageFormat::Jpeg)
                .is_ok()
                && !buf.is_empty()
            {
                return (
                    "image/jpeg".to_string(),
                    format!("data:image/jpeg;base64,{}", encode_base64(&buf)),
                    dims,
                );
            }
        }
    }

    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() <= 4 * 1024 * 1024 {
            let mime = match ext {
                "jpg" | "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                "gif" => "image/gif",
                _ => "image/png",
            };
            return (
                mime.to_string(),
                format!("data:{mime};base64,{}", encode_base64(&bytes)),
                dims,
            );
        }
    }
    (String::new(), String::new(), dims)
}

// ─────────────────────────────────────────────────────────────────────────────
// Deterministic Key-Signal Extraction (Dates, Amounts, Emails, URLs, Outline)
// ─────────────────────────────────────────────────────────────────────────────

fn collect_unique_matches(re: &Regex, text: &str, limit: usize) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for m in re.find_iter(text) {
        let s = m.as_str().trim().trim_end_matches(['.', ',', ';', ')', ']', '，', '。']).to_string();
        if !s.is_empty() && seen.insert(s.clone()) {
            out.push(s);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Extract fast, deterministic structured clues from extracted text (dates,
/// currency amounts, emails, URLs, CSV headers, JSON keys, Markdown headings).
pub fn extract_key_signals(text: &str, ext: &str) -> Vec<String> {
    let mut facts: Vec<String> = Vec::new();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return facts;
    }
    let line_count = trimmed.lines().count();
    let char_count = trimmed.chars().count();
    facts.push(format!("文本统计：{line_count} 行 · {char_count} 字符"));

    if matches!(ext, "csv" | "tsv") {
        let sep = if ext == "tsv" { '\t' } else { ',' };
        if let Some(header) = trimmed.lines().find(|l| !l.trim().is_empty()) {
            let cols: Vec<&str> = header
                .split(sep)
                .map(|c| c.trim().trim_matches('"'))
                .filter(|c| !c.is_empty())
                .take(10)
                .collect();
            if !cols.is_empty() {
                facts.push(format!("表头字段：{}", cols.join("、")));
            }
        }
    } else if ext == "json" {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(obj) = val.as_object() {
                let keys: Vec<&str> = obj.keys().map(String::as_str).take(10).collect();
                facts.push(format!("JSON 顶层键（共 {} 个）：{}", obj.len(), keys.join("、")));
            } else if let Some(arr) = val.as_array() {
                facts.push(format!("JSON 数组长度：{} 条", arr.len()));
            }
        }
    } else if ext == "md" {
        let headings: Vec<&str> = trimmed
            .lines()
            .filter_map(|l| {
                let t = l.trim();
                if t.starts_with('#') {
                    let clean = t.trim_start_matches('#').trim();
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
                None
            })
            .take(6)
            .collect();
        if !headings.is_empty() {
            facts.push(format!("章节脉络：{}", headings.join(" / ")));
        }
    } else if ext == "log" {
        let err_n = trimmed
            .lines()
            .filter(|l| {
                let u = l.to_ascii_uppercase();
                u.contains("ERROR") || u.contains("FATAL") || u.contains("EXCEPTION")
            })
            .count();
        if err_n > 0 {
            facts.push(format!("检测到 {err_n} 行 ERROR / Exception 日志"));
        }
    }

    if let Ok(re_date) = Regex::new(r"(?:20\d{2}[-/\.年]\d{1,2}[-/\.月]\d{1,2}日?|\b\d{1,2}月\d{1,2}日)") {
        let dates = collect_unique_matches(&re_date, trimmed, 5);
        if !dates.is_empty() {
            facts.push(format!("日期线索：{}", dates.join("、")));
        }
    }
    if let Ok(re_money) = Regex::new(r"(?:[¥￥$€]\s*\d[\d,]*(?:\.\d+)?|\d[\d,]*(?:\.\d+)?\s*(?:万元|元|美元|日元))") {
        let amounts = collect_unique_matches(&re_money, trimmed, 5);
        if !amounts.is_empty() {
            facts.push(format!("金额线索：{}", amounts.join("、")));
        }
    }
    if let Ok(re_email) = Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}") {
        let emails = collect_unique_matches(&re_email, trimmed, 3);
        if !emails.is_empty() {
            facts.push(format!("邮箱：{}", emails.join("、")));
        }
    }
    if let Ok(re_url) = Regex::new(r"https?://[^\s<>\]\)\x22'\u{3000}-\u{9fff}]+") {
        let urls = collect_unique_matches(&re_url, trimmed, 3);
        if !urls.is_empty() {
            facts.push(format!("链接：{}", urls.join("、")));
        }
    }

    facts
}

/// Inspect any local file or directory strictly read-only, extracting text,
/// image previews, OCR text, and deterministic key facts.
pub fn inspect_path(path: &Path) -> Option<FileInspection> {
    let meta = std::fs::metadata(path).ok()?;
    let is_dir = meta.is_dir();
    let size_bytes = if is_dir { 0 } else { meta.len() };
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("文件")
        .to_string();
    let extension = if is_dir {
        String::new()
    } else {
        path.extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let path_str = path.to_string_lossy().to_string();

    if is_dir {
        let mut names: Vec<String> = Vec::new();
        let mut ext_counts: BTreeMap<String, usize> = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let fn_str = entry.file_name().to_string_lossy().to_string();
                if fn_str.starts_with('.') {
                    continue;
                }
                let ep = entry.path();
                let label = if ep.is_dir() {
                    format!("{fn_str}/")
                } else {
                    let e = ep
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| format!(".{}", s.to_ascii_lowercase()))
                        .unwrap_or_else(|| "无扩展名".to_string());
                    *ext_counts.entry(e).or_insert(0) += 1;
                    fn_str
                };
                names.push(label);
            }
        }
        names.sort();
        let total = names.len();
        let mut key_facts = vec![format!("文件夹共 {total} 项（只读扫描）")];
        if !ext_counts.is_empty() {
            let mut top: Vec<(String, usize)> = ext_counts.into_iter().collect();
            top.sort_by(|a, b| b.1.cmp(&a.1));
            key_facts.push(format!(
                "类型分布：{}",
                top.iter()
                    .take(5)
                    .map(|(k, v)| format!("{k} ×{v}"))
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        let preview = names.into_iter().take(60).collect::<Vec<_>>().join("\n");
        return Some(FileInspection {
            path: path_str,
            name,
            extension,
            is_dir: true,
            size_bytes: 0,
            is_image: false,
            image_mime: String::new(),
            image_data_url: String::new(),
            kind_label: format!("文件夹 · {total}项"),
            key_facts,
            extracted_text: preview,
        });
    }

    let mut key_facts = vec![format!("文件大小：{}", format_size(size_bytes))];

    // 1. Images (including HEIC / TIFF / large Retina PNGs) + Vision Accurate OCR
    if matches!(
        extension.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "heic" | "heif" | "tiff" | "tif" | "bmp"
    ) {
        let (mime, data_url, dims) = prepare_image_payload(path, &extension);
        if let Some((w, h)) = dims {
            key_facts.push(format!("分辨率：{w}×{h}"));
        }
        let ocr = vision_ocr_image(path).unwrap_or_default();
        if !ocr.is_empty() {
            key_facts.extend(extract_key_signals(&ocr, "txt"));
        }
        let kind_label = if ocr.is_empty() {
            "图片".to_string()
        } else {
            format!("图片 · OCR {}字", ocr.chars().count())
        };
        return Some(FileInspection {
            path: path_str,
            name,
            extension,
            is_dir: false,
            size_bytes,
            is_image: true,
            image_mime: mime,
            image_data_url: data_url,
            kind_label,
            key_facts,
            extracted_text: ocr,
        });
    }

    // 2. PDF (native PDFKit + scanned page Vision OCR fallback)
    if extension == "pdf" {
        if let Some((pages, raw_text, used_ocr)) = extract_pdf(path) {
            let (bounded, truncated) = truncate_chars(&raw_text, MAX_EXTRACTED_CHARS);
            key_facts.push(format!(
                "页数：{pages} 页{}",
                if used_ocr { "（扫描件已走本地 OCR）" } else { "" }
            ));
            if !bounded.is_empty() {
                key_facts.extend(extract_key_signals(&bounded, "pdf"));
            }
            let extracted_text = if truncated {
                format!("{bounded}\n\n……（正文较长，已截取前 {MAX_EXTRACTED_CHARS} 字符）")
            } else {
                bounded
            };
            return Some(FileInspection {
                path: path_str,
                name,
                extension,
                is_dir: false,
                size_bytes,
                is_image: false,
                image_mime: String::new(),
                image_data_url: String::new(),
                kind_label: format!("PDF · {pages}页"),
                key_facts,
                extracted_text,
            });
        }
    }

    // 3. Word / RTF / ODT / HTML via built-in macOS `textutil`
    if matches!(
        extension.as_str(),
        "docx" | "doc" | "rtf" | "rtfd" | "odt" | "html" | "htm" | "webarchive"
    ) {
        if let Some(raw_text) = extract_via_textutil(path) {
            let (bounded, truncated) = truncate_chars(&raw_text, MAX_EXTRACTED_CHARS);
            key_facts.extend(extract_key_signals(&bounded, &extension));
            let extracted_text = if truncated {
                format!("{bounded}\n\n……（正文较长，已截取前 {MAX_EXTRACTED_CHARS} 字符）")
            } else {
                bounded
            };
            return Some(FileInspection {
                path: path_str,
                name,
                extension: extension.clone(),
                is_dir: false,
                size_bytes,
                is_image: false,
                image_mime: String::new(),
                image_data_url: String::new(),
                kind_label: format!("{} 文档", extension.to_ascii_uppercase()),
                key_facts,
                extracted_text,
            });
        }
    }

    // 4. PowerPoint (.pptx)
    if extension == "pptx" {
        if let Some((slides, raw_text)) = extract_pptx(path) {
            let (bounded, truncated) = truncate_chars(&raw_text, MAX_EXTRACTED_CHARS);
            key_facts.push(format!("幻灯片共 {slides} 页"));
            key_facts.extend(extract_key_signals(&bounded, "pptx"));
            let extracted_text = if truncated {
                format!("{bounded}\n\n……（内容较长，已截取前 {MAX_EXTRACTED_CHARS} 字符）")
            } else {
                bounded
            };
            return Some(FileInspection {
                path: path_str,
                name,
                extension,
                is_dir: false,
                size_bytes,
                is_image: false,
                image_mime: String::new(),
                image_data_url: String::new(),
                kind_label: format!("PPTX · {slides}页"),
                key_facts,
                extracted_text,
            });
        }
    }

    // 5. Excel (.xlsx)
    if extension == "xlsx" {
        if let Some((sheets, raw_text)) = extract_xlsx(path) {
            let (bounded, truncated) = truncate_chars(&raw_text, MAX_EXTRACTED_CHARS);
            key_facts.push(format!("工作表共 {sheets} 个"));
            key_facts.extend(extract_key_signals(&bounded, "xlsx"));
            let extracted_text = if truncated {
                format!("{bounded}\n\n……（表格较长，已截取前 {MAX_EXTRACTED_CHARS} 字符）")
            } else {
                bounded
            };
            return Some(FileInspection {
                path: path_str,
                name,
                extension,
                is_dir: false,
                size_bytes,
                is_image: false,
                image_mime: String::new(),
                image_data_url: String::new(),
                kind_label: format!("XLSX · {sheets}表"),
                key_facts,
                extracted_text,
            });
        }
    }

    // 6. Archives (.zip / .tar / .tar.gz / .tgz)
    let lower_name = name.to_ascii_lowercase();
    if matches!(extension.as_str(), "zip" | "tar" | "tgz")
        || lower_name.ends_with(".tar.gz")
        || lower_name.ends_with(".tar.bz2")
        || lower_name.ends_with(".tar.xz")
    {
        if let Some((count, listing, arch_facts)) = extract_archive_listing(path, &extension) {
            key_facts.extend(arch_facts);
            return Some(FileInspection {
                path: path_str,
                name,
                extension,
                is_dir: false,
                size_bytes,
                is_image: false,
                image_mime: String::new(),
                image_data_url: String::new(),
                kind_label: format!("压缩包 · {count}项"),
                key_facts,
                extracted_text: listing,
            });
        }
    }

    // 7. Audio / Video metadata via macOS Spotlight (`mdls`)
    if matches!(
        extension.as_str(),
        "mp3" | "m4a" | "flac" | "wav" | "aac" | "ogg" | "mp4" | "mov" | "mkv" | "webm"
    ) {
        key_facts.extend(extract_media_metadata(path));
        return Some(FileInspection {
            path: path_str,
            name,
            extension: extension.clone(),
            is_dir: false,
            size_bytes,
            is_image: false,
            image_mime: String::new(),
            image_data_url: String::new(),
            kind_label: format!("音视频 · {}", extension.to_ascii_uppercase()),
            key_facts,
            extracted_text: String::new(),
        });
    }

    // 8. Plain text / Markdown / CSV / JSON / Code / Logs (with GB18030 fallback)
    if let Some(raw_text) = read_text_with_charset_fallback(path, MAX_RAW_TEXT_BYTES) {
        let (bounded, truncated) = truncate_chars(&raw_text, MAX_EXTRACTED_CHARS);
        let lines = bounded.lines().count();
        key_facts.extend(extract_key_signals(&bounded, &extension));
        let extracted_text = if truncated {
            format!("{bounded}\n\n……（文本较长，已截取前 {MAX_EXTRACTED_CHARS} 字符）")
        } else {
            bounded
        };
        let kind_label = match extension.as_str() {
            "csv" | "tsv" => format!("{} · {}行", extension.to_ascii_uppercase(), lines),
            "md" => format!("Markdown · {lines}行"),
            "json" | "yaml" | "yml" | "toml" | "xml" => {
                format!("{} · {}行", extension.to_ascii_uppercase(), lines)
            }
            "" => format!("文本 · {lines}行"),
            other => format!(".{other} · {lines}行"),
        };
        return Some(FileInspection {
            path: path_str,
            name,
            extension,
            is_dir: false,
            size_bytes,
            is_image: false,
            image_mime: String::new(),
            image_data_url: String::new(),
            kind_label,
            key_facts,
            extracted_text,
        });
    }

    // 9. Fallback binary file
    Some(FileInspection {
        path: path_str,
        name,
        extension,
        is_dir: false,
        size_bytes,
        is_image: false,
        image_mime: String::new(),
        image_data_url: String::new(),
        kind_label: format!("文件 · {}", format_size(size_bytes)),
        key_facts,
        extracted_text: String::new(),
    })
}

/// Format an extracted file (or attachment) into a readable Markdown report for
/// instant offline/zero-LLM viewing and copying inside Quick Chat.
pub fn format_local_extract_markdown(
    name: &str,
    kind_label: &str,
    key_facts: &[String],
    extracted_text: &str,
) -> String {
    let mut out = String::new();
    if kind_label.is_empty() {
        out.push_str(&format!("### {name}\n"));
    } else {
        out.push_str(&format!("### {name}（{kind_label}）\n"));
    }
    if !key_facts.is_empty() {
        out.push_str("\n**基础与关键线索（本地只读提取）**\n");
        for f in key_facts {
            out.push_str(&format!("- {f}\n"));
        }
    }
    let clean = extracted_text.trim();
    if !clean.is_empty() {
        let (preview, truncated) = truncate_chars(clean, 8000);
        out.push_str("\n**提取文本内容**\n```text\n");
        out.push_str(&preview);
        if truncated {
            out.push_str("\n……（界面展示已截断，完整内容已随附件载入对话）");
        }
        out.push_str("\n```\n");
    } else {
        out.push_str("\n*未从该文件中检测到可直接提取的纯文本内容。*\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_key_signals_from_markdown_and_business_text() {
        let sample = "\
# 项目里程碑计划
## 费用与节点
截止日期：2026-12-15，预算约 ¥12,800.00（另含差旅 350元）。
联系人：alice@example.com，详情见 https://docs.example.com/spec
";
        let facts = extract_key_signals(sample, "md");
        let joined = facts.join("\n");
        assert!(joined.contains("项目里程碑计划"));
        assert!(joined.contains("2026-12-15"));
        assert!(joined.contains("¥12,800.00"));
        assert!(joined.contains("alice@example.com"));
        assert!(joined.contains("https://docs.example.com/spec"));
    }

    #[test]
    fn parses_pptx_and_xlsx_xml_cleanly() {
        let slide_xml = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>第一页标题</a:t></a:r></a:p><a:p><a:r><a:t>核心要点 A</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        assert_eq!(parse_pptx_slide_xml(slide_xml), "第一页标题\n核心要点 A");

        let shared_xml = r#"<sst><si><t>项目</t></si><si><t>预算</t></si><si><t>Asumi</t></si></sst>"#;
        let shared = parse_xlsx_shared_strings(shared_xml);
        assert_eq!(shared, vec!["项目", "预算", "Asumi"]);

        let sheet_xml = r#"<worksheet><sheetData><row r="1"><c t="s"><v>0</v></c><c t="s"><v>1</v></c></row><row r="2"><c t="s"><v>2</v></c><c><v>1024</v></c></row></sheetData></worksheet>"#;
        let rows = parse_xlsx_sheet_xml(sheet_xml, &shared, 10);
        assert_eq!(rows, vec![vec!["项目", "预算"], vec!["Asumi", "1024"]]);
    }

    #[test]
    fn inspects_csv_read_only_without_modifying_file() {
        let tmp = next_temp_file("inspect-test", "csv");
        let content = "日期,项目,金额\n2026-12-03,云服务,¥199.00\n";
        std::fs::write(&tmp, content).unwrap();
        let before = std::fs::read(&tmp).unwrap();

        let info = inspect_path(&tmp).expect("inspect ok");
        assert!(info.kind_label.starts_with("CSV"));
        assert!(info.key_facts.iter().any(|f| f.contains("表头字段：日期、项目、金额")));
        assert!(info.key_facts.iter().any(|f| f.contains("¥199.00")));
        assert_eq!(std::fs::read(&tmp).unwrap(), before);

        let _ = std::fs::remove_file(&tmp);
    }
}
