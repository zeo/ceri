// pure-rust multi-page pdf 1.4 writer implementing ceri-engine's print provider boundary

use ceri_engine::{PrintDocument, PrintOptions, PrintPage, PrintProvider, zlib_compress};
use std::fs;
use std::io::Write as _;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default)]
pub struct PdfPrintProvider;

impl PrintProvider for PdfPrintProvider {
    fn render_pdf(&self, document: &PrintDocument) -> Result<Vec<u8>, String> {
        encode_pdf(document)
    }
}

pub fn write_pdf(document: &PrintDocument, path: &Path) -> Result<usize, String> {
    let bytes = encode_pdf(document)?;
    fs::write(path, &bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    Ok(bytes.len())
}

// encodes a paginated print document as pdf 1.4 with flate streams, page boxes, and exact xref
pub fn encode_pdf(document: &PrintDocument) -> Result<Vec<u8>, String> {
    document.options.validate()?;
    if document.pages.is_empty() {
        return Err("cannot encode a pdf with zero pages".to_string());
    }
    let (default_paper_w, default_paper_h) = document.options.effective_page_size_pt();
    let page_count = document.pages.len();

    // object ids: 1 catalog, 2 pages, 3 info; then 4+3*i image, 5+3*i content, 6+3*i page
    let total_objects = 3 + page_count * 3;
    let mut out = Vec::with_capacity(4096 + page_count * 16_384);
    let mut offsets: Vec<usize> = vec![0; total_objects + 1];

    // pdf 1.4 header with 4 high-bit binary marker bytes per section 3.4.1
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let begin_obj = |out: &mut Vec<u8>, offsets: &mut [usize], id: usize| {
        offsets[id] = out.len();
        let _ = writeln!(out, "{id} 0 obj");
    };

    begin_obj(&mut out, &mut offsets, 1);
    out.extend_from_slice(b"<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    begin_obj(&mut out, &mut offsets, 2);
    out.extend_from_slice(b"<< /Type /Pages /Kids [");
    for i in 0..page_count {
        let page_obj = 6 + i * 3;
        let _ = write!(out, " {page_obj} 0 R");
    }
    let _ = write!(out, " ] /Count {page_count} >>\nendobj\n");

    begin_obj(&mut out, &mut offsets, 3);
    out.extend_from_slice(b"<< /Producer (Ceri)");
    if let Some(title) = document
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        out.extend_from_slice(b" /Title ");
        write_pdf_string(&mut out, title);
    }
    out.extend_from_slice(b" >>\nendobj\n");

    for (index, page) in document.pages.iter().enumerate() {
        let (paper_w, paper_h) = page
            .paper_size_pt
            .unwrap_or((default_paper_w, default_paper_h));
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
        let margins = page.margins_pt.unwrap_or(document.options.margins_pt);
        let [margin_top, margin_right, margin_bottom, margin_left] = margins;
        if margins.iter().any(|m| !m.is_finite() || *m < 0.0)
            || margin_left + margin_right >= paper_w - 0.5
            || margin_top + margin_bottom >= paper_h - 0.5
        {
            return Err(format!("invalid pdf page {index} margins {margins:?}"));
        }
        let printable_w = (paper_w - margin_left - margin_right).max(1.0);
        let printable_h = (paper_h - margin_top - margin_bottom).max(1.0);

        let img_obj = 4 + index * 3;
        let content_obj = 5 + index * 3;
        let page_obj = 6 + index * 3;

        let compressed_rgb = encode_page_rgb_flate(page)?;
        begin_obj(&mut out, &mut offsets, img_obj);
        let _ = write!(
            out,
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            page.width,
            page.height,
            compressed_rgb.len()
        );
        out.extend_from_slice(&compressed_rgb);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        // pdf coordinates originate at bottom-left; map printable box preserving dpi aspect
        let (draw_w, draw_h) = fit_draw_box(page, document.options, printable_w, printable_h);
        let draw_x = margin_left;
        let draw_y = (paper_h - margin_top - draw_h).max(0.0);
        let content = format!(
            "q\n{draw_w:.4} 0 0 {draw_h:.4} {draw_x:.4} {draw_y:.4} cm\n/Im{} Do\nQ\n",
            index + 1
        );
        let compressed_content = zlib_compress(content.as_bytes());
        begin_obj(&mut out, &mut offsets, content_obj);
        let _ = write!(
            out,
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed_content.len()
        );
        out.extend_from_slice(&compressed_content);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        begin_obj(&mut out, &mut offsets, page_obj);
        let _ = write!(
            out,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {paper_w:.4} {paper_h:.4}] /CropBox [0 0 {paper_w:.4} {paper_h:.4}] /Resources << /XObject << /Im{} {img_obj} 0 R >> >> /Contents {content_obj} 0 R >>\nendobj\n",
            index + 1
        );
    }

    // cross-reference table with strict 20-byte entries per pdf 1.4 section 3.4.3
    let xref_offset = out.len();
    let _ = write!(out, "xref\n0 {}\n0000000000 65535 f \n", total_objects + 1);
    for &offset in &offsets[1..] {
        let _ = writeln!(out, "{offset:010} 00000 n ");
    }
    let _ = write!(
        out,
        "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        total_objects + 1
    );
    Ok(out)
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

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) struct PdfSummary {
    pub(crate) page_count: usize,
    pub(crate) object_count: usize,
    pub(crate) media_box: [f32; 4],
    pub(crate) media_boxes: Vec<[f32; 4]>,
    pub(crate) image_sizes: Vec<(u32, u32)>,
    pub(crate) decompressed_images: Vec<Vec<u8>>,
    pub(crate) decompressed_contents: Vec<String>,
}

#[cfg(test)]
pub(crate) fn validate_pdf_structure(bytes: &[u8]) -> Result<PdfSummary, String> {
    use ceri_engine::zlib_decompress;

    if !bytes.starts_with(b"%PDF-1.4\n") {
        return Err("missing %PDF-1.4 header".to_string());
    }
    if !bytes.ends_with(b"%%EOF\n") {
        return Err("missing %%EOF trailer".to_string());
    }
    let startxref_tag = b"startxref\n";
    let startxref_pos = bytes
        .windows(startxref_tag.len())
        .rposition(|w| w == startxref_tag)
        .ok_or_else(|| "missing startxref".to_string())?;
    let after_startxref = &bytes[startxref_pos + startxref_tag.len()..];
    let nl = after_startxref
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| "malformed startxref offset".to_string())?;
    let xref_offset: usize = std::str::from_utf8(&after_startxref[..nl])
        .map_err(|_| "non-utf8 startxref offset".to_string())?
        .trim()
        .parse()
        .map_err(|_| "invalid startxref integer".to_string())?;

    let xref_slice = bytes
        .get(xref_offset..)
        .ok_or_else(|| "startxref offset out of bounds".to_string())?;
    if !xref_slice.starts_with(b"xref\n") {
        return Err("startxref does not point to xref table".to_string());
    }
    let xref_text_end = xref_slice
        .windows(b"trailer\n".len())
        .position(|w| w == b"trailer\n")
        .ok_or_else(|| "missing trailer after xref".to_string())?;
    let xref_text = std::str::from_utf8(&xref_slice[..xref_text_end])
        .map_err(|_| "non-utf8 xref table".to_string())?;
    let mut lines = xref_text.lines();
    assert_eq!(lines.next(), Some("xref"));
    let header = lines
        .next()
        .ok_or_else(|| "missing xref range".to_string())?;
    let mut range = header.split_whitespace();
    let first_id: usize = range
        .next()
        .ok_or("missing xref start")?
        .parse()
        .map_err(|_| "bad xref start")?;
    let count: usize = range
        .next()
        .ok_or("missing xref count")?
        .parse()
        .map_err(|_| "bad xref count")?;
    if first_id != 0 || count < 4 {
        return Err(format!("unexpected xref range {first_id} {count}"));
    }

    // verify every xref entry is strictly 20 bytes (including '\n') and points to "<id> 0 obj\n"
    let mut offsets = Vec::with_capacity(count);
    for (idx, line) in lines.enumerate() {
        if line.len() != 19 {
            return Err(format!("xref entry {idx} length {} != 19", line.len()));
        }
        let offset: usize = line[..10]
            .parse()
            .map_err(|_| format!("bad offset at xref entry {idx}"))?;
        let flag = &line[17..18];
        if idx == 0 {
            if flag != "f" {
                return Err("xref entry 0 must be free".to_string());
            }
        } else {
            if flag != "n" {
                return Err(format!("xref entry {idx} must be in-use"));
            }
            let prefix = format!("{idx} 0 obj\n");
            if !bytes
                .get(offset..)
                .is_some_and(|tail| tail.starts_with(prefix.as_bytes()))
            {
                return Err(format!(
                    "xref entry {idx} offset {offset} does not start with `{}`",
                    prefix.trim()
                ));
            }
        }
        offsets.push(offset);
    }
    if offsets.len() != count {
        return Err(format!(
            "expected {count} xref entries, found {}",
            offsets.len()
        ));
    }

    let obj_slice = |id: usize| -> Result<&[u8], String> {
        let start = offsets[id];
        let end = bytes[start..]
            .windows(b"endobj\n".len())
            .position(|w| w == b"endobj\n")
            .ok_or_else(|| format!("object {id} missing endobj"))?;
        Ok(&bytes[start..start + end + b"endobj\n".len()])
    };

    // parse page count from object 2 pages tree
    let pages_obj = std::str::from_utf8(obj_slice(2)?).map_err(|_| "non-utf8 pages obj")?;
    let count_marker = "/Count ";
    let count_at = pages_obj
        .find(count_marker)
        .ok_or_else(|| "missing /Count in pages object".to_string())?;
    let page_count: usize = pages_obj[count_at + count_marker.len()..]
        .split_whitespace()
        .next()
        .ok_or("missing /Count value")?
        .parse()
        .map_err(|_| "invalid /Count value")?;

    let mut image_sizes = Vec::with_capacity(page_count);
    let mut decompressed_images = Vec::with_capacity(page_count);
    let mut decompressed_contents = Vec::with_capacity(page_count);
    let mut media_boxes = Vec::with_capacity(page_count);
    let mut media_box = [0.0f32; 4];

    for i in 0..page_count {
        let img_raw = obj_slice(4 + i * 3)?;
        let stream_at = img_raw
            .windows(b"stream\n".len())
            .position(|w| w == b"stream\n")
            .ok_or("image object missing stream")?;
        let dict = std::str::from_utf8(&img_raw[..stream_at]).map_err(|_| "non-utf8 image dict")?;
        if !dict.contains("/Subtype /Image") || !dict.contains("/Filter /FlateDecode") {
            return Err(format!("page {i} image dict missing required keys: {dict}"));
        }
        let parse_u32 = |key: &str| -> Result<u32, String> {
            let at = dict.find(key).ok_or_else(|| format!("missing {key}"))?;
            dict[at + key.len()..]
                .split_whitespace()
                .next()
                .ok_or_else(|| format!("empty {key}"))?
                .parse()
                .map_err(|_| format!("invalid {key}"))
        };
        let w = parse_u32("/Width ")?;
        let h = parse_u32("/Height ")?;
        let len = parse_u32("/Length ")? as usize;
        let stream_start = stream_at + b"stream\n".len();
        let compressed = img_raw
            .get(stream_start..stream_start + len)
            .ok_or("image stream truncated")?;
        let rgb = zlib_decompress(compressed, (w as usize * h as usize * 3) + 16)
            .map_err(|error| format!("page {i} image inflate failed: {error}"))?;
        if rgb.len() != w as usize * h as usize * 3 {
            return Err(format!(
                "page {i} decompressed rgb length {} != {}",
                rgb.len(),
                w as usize * h as usize * 3
            ));
        }
        image_sizes.push((w, h));
        decompressed_images.push(rgb);

        let content_raw = obj_slice(5 + i * 3)?;
        let c_stream_at = content_raw
            .windows(b"stream\n".len())
            .position(|w| w == b"stream\n")
            .ok_or("content object missing stream")?;
        let c_dict = std::str::from_utf8(&content_raw[..c_stream_at])
            .map_err(|_| "non-utf8 content dict")?;
        let len_at = c_dict.find("/Length ").ok_or("content missing /Length")?;
        let c_len: usize = c_dict[len_at + "/Length ".len()..]
            .split_whitespace()
            .next()
            .ok_or("empty content /Length")?
            .parse()
            .map_err(|_| "bad content /Length")?;
        let c_start = c_stream_at + b"stream\n".len();
        let c_compressed = content_raw
            .get(c_start..c_start + c_len)
            .ok_or("content stream truncated")?;
        let c_bytes = zlib_decompress(c_compressed, 4096)
            .map_err(|error| format!("page {i} content inflate failed: {error}"))?;
        let c_text = String::from_utf8(c_bytes).map_err(|_| "non-utf8 content stream")?;
        if !c_text.contains(&format!("/Im{} Do", i + 1)) {
            return Err(format!("page {i} content missing /Im{} Do", i + 1));
        }
        decompressed_contents.push(c_text);

        let page_str = std::str::from_utf8(obj_slice(6 + i * 3)?).map_err(|_| "non-utf8 page")?;
        if !page_str.contains("/MediaBox [") || !page_str.contains("/CropBox [") {
            return Err(format!("page {i} missing MediaBox/CropBox"));
        }
        let mb_at = page_str.find("/MediaBox [").unwrap() + "/MediaBox [".len();
        let mb_end = page_str[mb_at..].find(']').ok_or("unclosed MediaBox")?;
        let nums: Vec<f32> = page_str[mb_at..mb_at + mb_end]
            .split_whitespace()
            .map(|s| s.parse::<f32>().map_err(|_| "bad MediaBox float"))
            .collect::<Result<_, _>>()?;
        if nums.len() != 4 {
            return Err("MediaBox must have 4 floats".to_string());
        }
        let current_box = [nums[0], nums[1], nums[2], nums[3]];
        if i == 0 {
            media_box = current_box;
        }
        media_boxes.push(current_box);
    }

    Ok(PdfSummary {
        page_count,
        object_count: count - 1,
        media_box,
        media_boxes,
        image_sizes,
        decompressed_images,
        decompressed_contents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ceri_engine::{Browser, EngineHost, ResourceBundle, Size};

    #[test]
    fn multi_page_html_prints_valid_flate_pdf_1_4_with_exact_xref_and_boxes() {
        let mut resources = ResourceBundle::default();
        // two distinct tall bands (page 1 red, page 2 blue) spanning > 1 a4 printable height
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<title>Report (Q1) \\ Draft</title>\
                  <style>html,body{margin:0;padding:0;background:#ffffff}\
                  .p1{height:1040px;background:#e02020}\
                  .p2{height:800px;background:#2040e0}</style>\
                  <div class='p1'></div><div class='p2'></div>"
                    .to_vec(),
            )
            .expect("insert html");
        let browser = Browser::new(resources);
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 800.0,
                height: 600.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("navigate");

        let opts = PrintOptions {
            dpi: 144.0,
            ..PrintOptions::a4()
        };
        let pdf = host
            .print_pdf(opts, &PdfPrintProvider)
            .expect("print multi-page pdf");
        let summary = validate_pdf_structure(&pdf).expect("valid pdf 1.4 structure");

        assert_eq!(summary.page_count, 2);
        assert_eq!(summary.object_count, 3 + 2 * 3);
        assert!((summary.media_box[2] - 595.28).abs() < 0.05);
        assert!((summary.media_box[3] - 841.89).abs() < 0.05);
        // 144 dpi scales css pixels by 1.5x vs 96 dpi
        assert!(summary.image_sizes[0].0 > 1000, "{:?}", summary.image_sizes);
        assert_eq!(summary.image_sizes[0], summary.image_sizes[1]);

        // page 1 center is red; page 2 top-third is blue; page 2 bottom padding is white
        let px = |page: usize, x: u32, y: u32| -> [u8; 3] {
            let (w, _) = summary.image_sizes[page];
            let at = (y as usize * w as usize + x as usize) * 3;
            let buf = &summary.decompressed_images[page];
            [buf[at], buf[at + 1], buf[at + 2]]
        };
        let (w, h) = summary.image_sizes[0];
        let p1 = px(0, w / 2, h / 2);
        assert!(p1[0] >= 210 && p1[2] <= 40, "page 1 red: {p1:?}");
        let p2_top = px(1, w / 2, h / 4);
        assert!(
            p2_top[2] >= 210 && p2_top[0] <= 40,
            "page 2 blue: {p2_top:?}"
        );

        // escaped pdf literal title is present in info object
        let raw = String::from_utf8_lossy(&pdf);
        assert!(raw.contains("/Title (Report \\(Q1\\) \\\\ Draft)"));

        // host viewport was restored cleanly after print_pdf
        assert_eq!(
            host.viewport(),
            Size {
                width: 800.0,
                height: 600.0
            }
        );
    }

    #[test]
    fn landscape_and_letter_options_swap_mediabox_and_respect_margins() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<style>body{margin:0;background:#10aa40}</style><div style='height:200px'></div>"
                    .to_vec(),
            )
            .expect("insert html");
        let mut host = EngineHost::new(
            Browser::new(resources),
            Size {
                width: 640.0,
                height: 480.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("navigate");

        let opts = PrintOptions {
            landscape: true,
            margins_pt: [72.0, 54.0, 72.0, 54.0],
            dpi: 72.0,
            ..PrintOptions::letter()
        };
        let pdf = host
            .print_pdf(opts, &PdfPrintProvider)
            .expect("landscape letter pdf");
        let summary = validate_pdf_structure(&pdf).expect("valid landscape pdf");
        assert_eq!(summary.page_count, 1);
        assert!((summary.media_box[2] - 792.0).abs() < 0.05);
        assert!((summary.media_box[3] - 612.0).abs() < 0.05);
        assert!(summary.decompressed_contents[0].contains("54.0000"));
    }

    #[test]
    fn encode_pdf_rejects_empty_and_mismatched_pages() {
        let empty = PrintDocument {
            title: None,
            options: PrintOptions::default(),
            pages: Vec::new(),
        };
        assert!(encode_pdf(&empty).is_err());

        let bad_len = PrintDocument {
            title: None,
            options: PrintOptions::default(),
            pages: vec![PrintPage {
                width: 4,
                height: 4,
                rgba: vec![0; 12],
                paper_size_pt: None,
                margins_pt: None,
            }],
        };
        assert!(encode_pdf(&bad_len).is_err());

        // write_pdf persists valid utf-16be titled pdf to disk
        let valid = PrintDocument {
            title: Some("Café".to_string()),
            options: PrintOptions::default(),
            pages: vec![PrintPage {
                width: 2,
                height: 2,
                rgba: [100, 150, 200, 255].repeat(4),
                paper_size_pt: None,
                margins_pt: None,
            }],
        };
        let tmp = std::env::temp_dir().join(format!("ceri-print-test-{}.pdf", std::process::id()));
        let written = write_pdf(&valid, &tmp).expect("write pdf file");
        let on_disk = fs::read(&tmp).expect("read written pdf");
        let _ = fs::remove_file(&tmp);
        assert_eq!(on_disk.len(), written);
        let summary = validate_pdf_structure(&on_disk).expect("valid on-disk pdf");
        assert_eq!(summary.page_count, 1);
        assert!(String::from_utf8_lossy(&on_disk).contains("/Title <FEFF"));
    }

    #[test]
    fn at_page_first_media_print_forced_breaks_and_named_pages_render_to_pdf() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/print.css",
                "text/css; charset=utf-8",
                br#"
                * { margin: 0; padding: 0; box-sizing: border-box; }
                @page { size: 400px 300px; margin: 20px; background: #ffffff; }
                @page :first { margin-top: 60px; }
                @page wide { size: 600px 300px; margin: 10px; background: #ffffff; }
                .screen-only { height: 220px; background: #e02020; }
                .print-only { display: none; }
                @media print {
                    .screen-only { display: none; }
                    .print-only { display: block; height: 120px; background: #10a040; }
                    .chapter { break-before: page; height: 120px; background: #2040e0; }
                    .spread { page: wide; height: 120px; background: #9020b0; }
                }
                "#
                .to_vec(),
            )
            .expect("insert css");
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<!doctype html><html><head><title>Paged Spec</title>
                <link rel="stylesheet" href="/print.css"></head><body>
                <div class="screen-only"></div>
                <div class="print-only"></div>
                <div class="chapter"></div>
                <div class="spread"></div>
                </body></html>"#
                    .to_vec(),
            )
            .expect("insert html");

        let mut host = EngineHost::new(
            Browser::new(resources),
            Size {
                width: 400.0,
                height: 300.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("navigate");

        let opts = PrintOptions {
            dpi: 96.0,
            ..PrintOptions::a4()
        };
        let pdf = host
            .print_pdf(opts, &PdfPrintProvider)
            .expect("render paged css pdf");
        let summary = validate_pdf_structure(&pdf).expect("valid paged pdf");
        assert_eq!(summary.page_count, 3);
        // 400x300 css px -> 300x225 pt; named wide 600x300 css px -> 450x225 pt
        assert!((summary.media_boxes[0][2] - 300.0).abs() < 0.05);
        assert!((summary.media_boxes[0][3] - 225.0).abs() < 0.05);
        assert!((summary.media_boxes[1][2] - 300.0).abs() < 0.05);
        assert!((summary.media_boxes[1][3] - 225.0).abs() < 0.05);
        assert!((summary.media_boxes[2][2] - 450.0).abs() < 0.05);
        assert!((summary.media_boxes[2][3] - 225.0).abs() < 0.05);
        assert_eq!(
            summary.image_sizes,
            vec![(400, 300), (400, 300), (600, 300)]
        );

        let px = |page: usize, x: u32, y: u32| -> [u8; 3] {
            let (w, _) = summary.image_sizes[page];
            let at = (y as usize * w as usize + x as usize) * 3;
            let buf = &summary.decompressed_images[page];
            [buf[at], buf[at + 1], buf[at + 2]]
        };
        // page 0 matches :first (margin-top 60px) and shows green .print-only while hiding red .screen-only
        assert_eq!(px(0, 100, 40), [255, 255, 255]);
        assert_eq!(px(0, 10, 100), [255, 255, 255]);
        let p0 = px(0, 100, 100);
        assert!(p0[1] >= 150 && p0[0] <= 30, "page 0 green: {p0:?}");

        // page 1 forced by break-before: page has base 20px top margin and blue .chapter
        assert_eq!(px(1, 100, 10), [255, 255, 255]);
        let p1 = px(1, 100, 50);
        assert!(p1[2] >= 210 && p1[0] <= 40, "page 1 blue: {p1:?}");

        // page 2 uses named @page wide (10px margin) and purple .spread
        assert_eq!(px(2, 100, 5), [255, 255, 255]);
        let p2 = px(2, 100, 50);
        assert!(
            p2[0] >= 130 && p2[2] >= 160 && p2[1] <= 40,
            "page 2 purple: {p2:?}"
        );

        // screen media state is restored after printing: screen frame renders red .screen-only
        let frame = host
            .render()
            .expect("screen frame")
            .expect("initial screen frame");
        let screen_px =
            &frame.canvas.rgba_pixels()[(50 * frame.canvas.width() as usize + 50) * 4..];
        assert!(
            screen_px[0] >= 210 && screen_px[1] <= 40,
            "screen restored red: {:?}",
            &screen_px[..4]
        );
    }
}
