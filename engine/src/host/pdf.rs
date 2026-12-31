// pure-rust multi-page pdf 1.4 writer for paginated PrintDocument output

use super::{PrintDocument, PrintOptions, PrintPage};
use crate::deflate::zlib_compress;
use std::io::Write as _;

// a pdf 1.4 file written page by page, with flate streams, page boxes, and exact xref
pub struct PdfWriter {
    out: Vec<u8>,
    offsets: Vec<usize>,
    pages: usize,
    added: usize,
}

impl PdfWriter {
    pub fn new(pages: usize, title: Option<&str>) -> Result<Self, String> {
        if pages == 0 {
            return Err("cannot encode a pdf with zero pages".to_string());
        }
        // object ids: 1 catalog, 2 pages, 3 info; then 4+3*i image, 5+3*i content, 6+3*i page
        let mut writer = Self {
            out: Vec::with_capacity(4096 + pages * 16_384),
            offsets: vec![0; 3 + pages * 3 + 1],
            pages,
            added: 0,
        };
        // pdf 1.4 header with 4 high-bit binary marker bytes per section 3.4.1
        writer
            .out
            .extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

        writer.begin(1);
        writer
            .out
            .extend_from_slice(b"<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

        writer.begin(2);
        writer.out.extend_from_slice(b"<< /Type /Pages /Kids [");
        for i in 0..pages {
            let page_obj = 6 + i * 3;
            let _ = write!(writer.out, " {page_obj} 0 R");
        }
        let _ = write!(writer.out, " ] /Count {pages} >>\nendobj\n");

        writer.begin(3);
        writer.out.extend_from_slice(b"<< /Producer (Ceri)");
        if let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) {
            writer.out.extend_from_slice(b" /Title ");
            write_pdf_string(&mut writer.out, title);
        }
        writer.out.extend_from_slice(b" >>\nendobj\n");
        Ok(writer)
    }

    fn begin(&mut self, id: usize) {
        self.offsets[id] = self.out.len();
        let _ = writeln!(self.out, "{id} 0 obj");
    }

    fn stream(&mut self, id: usize, head: &str, compressed: &[u8]) {
        self.begin(id);
        let _ = write!(
            self.out,
            "<< {head}/Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        );
        self.out.extend_from_slice(compressed);
        self.out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    pub(crate) fn add(&mut self, page: &PrintPage, options: PrintOptions) -> Result<(), String> {
        let index = self.added;
        let (paper_w, paper_h) = page
            .paper_size_pt
            .unwrap_or_else(|| options.effective_page_size_pt());
        if !paper_w.is_finite()
            || !paper_h.is_finite()
            || paper_w < 1.0
            || paper_h < 1.0
            || paper_w > 14_400.0
            || paper_h > 14_400.0
        {
            return Err(format!(
                "invalid pdf page {index} dimensions {paper_w}x{paper_h} pt"
            ));
        }
        let margins = page.margins_pt.unwrap_or(options.margins_pt);
        let [margin_top, margin_right, margin_bottom, margin_left] = margins;
        if margins.iter().any(|m| !m.is_finite() || *m < 0.0)
            || margin_left + margin_right >= paper_w - 0.5
            || margin_top + margin_bottom >= paper_h - 0.5
        {
            return Err(format!("invalid pdf page {index} margins {margins:?}"));
        }
        let printable_w = (paper_w - margin_left - margin_right).max(1.0);
        let printable_h = (paper_h - margin_top - margin_bottom).max(1.0);

        let (draw_w, draw_h) = if margins == [0.0; 4] {
            (paper_w, paper_h)
        } else {
            fit_draw_box(page, options, printable_w, printable_h)
        };
        self.place(
            &PressedPage::of(page)?,
            (paper_w, paper_h),
            margins,
            (draw_w, draw_h),
        )
    }

    fn place(
        &mut self,
        pressed: &PressedPage,
        (paper_w, paper_h): (f32, f32),
        [margin_top, _, _, margin_left]: [f32; 4],
        (draw_w, draw_h): (f32, f32),
    ) -> Result<(), String> {
        let index = self.added;
        if index == self.pages {
            return Err("the pdf has all its pages".to_string());
        }
        let img_obj = 4 + index * 3;
        let content_obj = 5 + index * 3;
        let page_obj = 6 + index * 3;

        let head = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 ",
            pressed.width, pressed.height,
        );
        self.stream(img_obj, &head, &pressed.data);

        // pdf coordinates originate at bottom-left; map printable box preserving dpi aspect
        let draw_x = margin_left;
        let draw_y = (paper_h - margin_top - draw_h).max(0.0);
        let content = format!(
            "q\n{draw_w:.4} 0 0 {draw_h:.4} {draw_x:.4} {draw_y:.4} cm\n/Im{} Do\nQ\n",
            index + 1
        );
        self.stream(content_obj, "", &zlib_compress(content.as_bytes()));

        self.begin(page_obj);
        let _ = write!(
            self.out,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {paper_w:.4} {paper_h:.4}] /CropBox [0 0 {paper_w:.4} {paper_h:.4}] /Resources << /XObject << /Im{} {img_obj} 0 R >> >> /Contents {content_obj} 0 R >>\nendobj\n",
            index + 1
        );
        self.added += 1;
        Ok(())
    }

    // a page that fills its sheet, compressed beforehand
    pub fn add_pressed(&mut self, page: &PressedPage, size_pt: (f32, f32)) -> Result<(), String> {
        self.place(page, size_pt, [0.0; 4], size_pt)
    }

    pub fn finish(mut self) -> Vec<u8> {
        debug_assert_eq!(self.added, self.pages);
        // cross-reference table with strict 20-byte entries per pdf 1.4 section 3.4.3
        let xref_offset = self.out.len();
        let objects = self.offsets.len();
        let _ = write!(self.out, "xref\n0 {objects}\n0000000000 65535 f \n");
        for &offset in &self.offsets[1..] {
            let _ = writeln!(self.out, "{offset:010} 00000 n ");
        }
        let _ = write!(
            self.out,
            "trailer\n<< /Size {objects} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        );
        self.out
    }
}

// the picture of a page without its transparency, compressed as a pdf holds it
#[derive(Clone, Debug, PartialEq)]
pub struct PressedPage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl PressedPage {
    pub(crate) fn of(page: &PrintPage) -> Result<Self, String> {
        Ok(Self {
            width: page.width,
            height: page.height,
            data: encode_page_rgb_flate(page)?,
        })
    }
}

pub fn encode_pdf(document: &PrintDocument) -> Result<Vec<u8>, String> {
    document.options.validate()?;
    let mut writer = PdfWriter::new(document.pages.len(), document.title.as_deref())?;
    for page in &document.pages {
        writer.add(page, document.options)?;
    }
    Ok(writer.finish())
}

fn fit_draw_box(
    page: &PrintPage,
    options: PrintOptions,
    printable_w: f32,
    printable_h: f32,
) -> (f32, f32) {
    // convert raster pixels back to points using dpi, clamped to the printable box
    let px_to_pt = 72.0 / options.dpi;
    let raw_w = (page.width as f32 * px_to_pt).min(printable_w);
    let raw_h = (page.height as f32 * px_to_pt).min(printable_h);
    (raw_w.max(1.0), raw_h.max(1.0))
}

fn encode_page_rgb_flate(page: &PrintPage) -> Result<Vec<u8>, String> {
    if page.width == 0 || page.height == 0 {
        return Err("pdf page dimensions must be non-zero".to_string());
    }
    let pixel_count = (page.width as usize)
        .checked_mul(page.height as usize)
        .ok_or_else(|| "pdf page pixel count overflowed".to_string())?;
    let expected_rgba = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "pdf page rgba size overflowed".to_string())?;
    if page.rgba.len() != expected_rgba {
        return Err(format!(
            "pdf page rgba length {} does not match {}x{}x4",
            page.rgba.len(),
            page.width,
            page.height
        ));
    }
    // composite premultiplied rgba over white paper into packed 24-bit rgb
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for &[r, g, b, a] in page.rgba.as_chunks::<4>().0 {
        let inv_a = 255 - a;
        rgb.push(r.saturating_add(inv_a));
        rgb.push(g.saturating_add(inv_a));
        rgb.push(b.saturating_add(inv_a));
    }
    Ok(zlib_compress(&rgb))
}

fn write_pdf_string(out: &mut Vec<u8>, text: &str) {
    if text.is_ascii() {
        out.push(b'(');
        for byte in text.bytes() {
            match byte {
                b'(' | b')' | b'\\' => {
                    out.push(b'\\');
                    out.push(byte);
                }
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x20..=0x7e => out.push(byte),
                other => {
                    let _ = write!(out, "\\{other:03o}");
                }
            }
        }
        out.push(b')');
    } else {
        // hex-encoded utf-16be with bom for non-ascii pdf text strings
        out.extend_from_slice(b"<FEFF");
        for unit in text.encode_utf16() {
            let _ = write!(out, "{unit:04X}");
        }
        out.push(b'>');
    }
}
