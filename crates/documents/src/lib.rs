use office_oxide::{DocumentFormat, options::ParseOptions};
use std::io::{self, Write};
use wasm_bindgen::prelude::*;

const TOO_LARGE: &str = "Document exceeds the attachment limit";

pub(crate) fn refine(fmt: DocumentFormat, b: &[u8]) -> DocumentFormat {
    if b.len() < 4 {
        return fmt;
    }
    let m = &b[..4];
    let is_zip = m == [0x50, 0x4B, 0x03, 0x04];
    let is_cfb = m == [0xD0, 0xCF, 0x11, 0xE0];
    match fmt {
        DocumentFormat::Doc if is_zip => DocumentFormat::Docx,
        DocumentFormat::Xls if is_zip => DocumentFormat::Xlsx,
        DocumentFormat::Ppt if is_zip => DocumentFormat::Pptx,
        DocumentFormat::Docx if is_cfb => DocumentFormat::Doc,
        DocumentFormat::Xlsx if is_cfb => DocumentFormat::Xls,
        DocumentFormat::Pptx if is_cfb => DocumentFormat::Ppt,
        f => f,
    }
}

#[wasm_bindgen]
pub struct DocumentInput(Vec<u8>);

#[wasm_bindgen]
impl DocumentInput {
    #[wasm_bindgen(constructor)]
    pub fn new(size: usize) -> Self {
        Self(Vec::with_capacity(size))
    }

    pub fn append(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    pub fn finish(self, kind: &str, limit: usize) -> Result<String, String> {
        extract(kind, self.0, limit)
    }
}

#[wasm_bindgen]
pub fn extract(kind: &str, buf: Vec<u8>, limit: usize) -> Result<String, String> {
    if buf.is_empty() {
        return Err("The file is empty".into());
    }
    let text = convert(kind, buf, limit)?;
    if text.len() > limit {
        return Err(TOO_LARGE.into());
    }
    Ok(text)
}

fn page_has_images(doc: &pdf_oxide::PdfDocument, index: usize) -> Option<bool> {
    let page = doc.get_page(index).ok()?;
    let resources = doc.resolve_object(page.as_dict()?.get("Resources")?).ok()?;
    let objects = doc
        .resolve_object(resources.as_dict()?.get("XObject")?)
        .ok()?;
    Some(
        objects
            .as_dict()?
            .values()
            .filter_map(|obj| obj.as_reference())
            .any(|id| !doc.is_form_xobject(id)),
    )
}

struct SheetOutput {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for SheetOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other(TOO_LARGE));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn convert(kind: &str, buf: Vec<u8>, limit: usize) -> Result<String, String> {
    if kind == "pdf" {
        let large = buf.len() > 8 * 1024 * 1024;
        let mut doc = pdf_oxide::PdfDocument::from_bytes(buf).map_err(|e| e.to_string())?;
        doc.source_bytes = Vec::new();
        if doc.is_encrypted() {
            return Err("Encrypted PDFs are not supported".into());
        }
        let mut options = pdf_oxide::converters::ConversionOptions::default();
        let mut md = String::new();
        for i in 0..doc.page_count().map_err(|e| e.to_string())? {
            options.extract_tables = !large || page_has_images(&doc, i) != Some(true);
            let page = doc.to_markdown(i, &options).map_err(|e| e.to_string())?;
            if page.trim().is_empty() {
                continue;
            }
            let separator = if md.is_empty() { "" } else { "\n---\n\n" };
            if md.len() + separator.len() + page.len() > limit {
                return Err(TOO_LARGE.into());
            }
            if md.is_empty() {
                md = page;
            } else {
                md.push_str(separator);
                md.push_str(&page);
            }
        }
        if md.is_empty() {
            return Err("PDF contains no selectable text".into());
        }
        return Ok(md);
    }
    let fmt = match kind {
        "docx" => DocumentFormat::Docx,
        "xlsx" => DocumentFormat::Xlsx,
        "pptx" => DocumentFormat::Pptx,
        "doc" => DocumentFormat::Doc,
        "xls" => DocumentFormat::Xls,
        "ppt" => DocumentFormat::Ppt,
        _ => return Err("Unsupported document format".into()),
    };
    let fmt = refine(fmt, &buf);
    let mut options = ParseOptions::default();
    options.lazy_pictures = true;
    let doc = office_oxide::Document::from_reader_with(io::Cursor::new(buf), fmt, &options)
        .map_err(|e| e.to_string())?;
    if doc.as_xlsx().is_some() {
        let mut out = SheetOutput {
            bytes: Vec::new(),
            limit,
        };
        doc.write_markdown(&mut out).map_err(|e| e.to_string())?;
        return String::from_utf8(out.bytes).map_err(|e| e.to_string());
    }
    Ok(doc.to_markdown())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn office_containers_override_mismatched_extensions() {
        assert!(matches!(
            refine(DocumentFormat::Doc, b"PK\x03\x04"),
            DocumentFormat::Docx
        ));
        assert!(matches!(
            refine(DocumentFormat::Xlsx, &[0xd0, 0xcf, 0x11, 0xe0]),
            DocumentFormat::Xls
        ));
    }
    #[test]
    fn sheet_output_never_copies_over_budget_or_splits_a_write() {
        let mut out = SheetOutput {
            bytes: Vec::new(),
            limit: 5,
        };
        out.write_all("🦀".as_bytes()).unwrap();
        assert_eq!(out.write_all(b"ab").unwrap_err().to_string(), TOO_LARGE);
        out.write_all(b"!").unwrap();
        assert_eq!(out.bytes, "🦀!".as_bytes());
    }

    #[test]
    fn unsupported_or_empty_documents_are_rejected() {
        assert!(extract("pdf", vec![], 100).is_err());
        assert!(extract("unknown", vec![1], 100).is_err());
    }
}
