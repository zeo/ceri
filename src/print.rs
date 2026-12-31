// pure-rust multi-page pdf 1.4 writer implementing ceri-engine's print provider boundary

pub use ceri_engine::encode_pdf;
use ceri_engine::{
    A11yNode, AccessibilitySnapshot, PrintDocument, PrintOptions, PrintProvider, zlib_compress,
    zlib_decompress,
};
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfUaOptions {
    pub tagged: bool,
    pub document_outline: bool,
    pub language: String,
}

impl Default for PdfUaOptions {
    fn default() -> Self {
        Self {
            tagged: true,
            document_outline: true,
            language: "en-US".to_string(),
        }
    }
}

pub fn write_pdf(document: &PrintDocument, path: &Path) -> Result<usize, String> {
    let bytes = encode_pdf(document)?;
    fs::write(path, &bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    Ok(bytes.len())
}

pub fn encode_tagged_pdf(
    document: &PrintDocument,
    accessibility: Option<&AccessibilitySnapshot>,
    ua: &PdfUaOptions,
) -> Result<Vec<u8>, String> {
    let base = encode_pdf(document)?;
    tag_pdf_bytes(&base, accessibility, ua, Some(&document.options))
}

pub fn write_tagged_pdf(
    document: &PrintDocument,
    accessibility: Option<&AccessibilitySnapshot>,
    ua: &PdfUaOptions,
    path: &Path,
) -> Result<usize, String> {
    let bytes = encode_tagged_pdf(document, accessibility, ua)?;
    fs::write(path, &bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    Ok(bytes.len())
}

struct ParsedPdf {
    objects: Vec<Vec<u8>>,
    page_count: usize,
    page_boxes: Vec<[f32; 4]>,
}

struct TagElement {
    tag: &'static str,
    title: Option<String>,
    alt: Option<String>,
    actual_text: Option<String>,
    page_idx: usize,
    y_pt: f32,
    heading_level: Option<u8>,
    mcid: Option<usize>,
    children: Vec<TagElement>,
}

struct OutlineEntry {
    title: String,
    page_obj: usize,
    y_pt: f32,
    children: Vec<OutlineEntry>,
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_base_pdf(bytes: &[u8]) -> Result<ParsedPdf, String> {
    if !bytes.starts_with(b"%PDF-1.4\n") {
        return Err("missing %PDF-1.4 header".to_string());
    }
    let startxref_tag = b"startxref\n";
    let startxref_pos = bytes
        .windows(startxref_tag.len())
        .rposition(|w| w == startxref_tag)
        .ok_or_else(|| "missing startxref".to_string())?;
    let after = &bytes[startxref_pos + startxref_tag.len()..];
    let nl = after
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| "malformed startxref offset".to_string())?;
    let xref_offset: usize = std::str::from_utf8(&after[..nl])
        .map_err(|_| "non-utf8 startxref offset".to_string())?
        .trim()
        .parse()
        .map_err(|_| "invalid startxref integer".to_string())?;
    let xref_slice = bytes
        .get(xref_offset..)
        .ok_or_else(|| "startxref offset out of bounds".to_string())?;
    let trailer_pos = xref_slice
        .windows(b"trailer\n".len())
        .position(|w| w == b"trailer\n")
        .ok_or_else(|| "missing trailer after xref".to_string())?;
    let xref_text = std::str::from_utf8(&xref_slice[..trailer_pos])
        .map_err(|_| "non-utf8 xref table".to_string())?;
    let mut lines = xref_text.lines();
    if lines.next() != Some("xref") {
        return Err("missing xref header".to_string());
    }
    let range_line = lines
        .next()
        .ok_or_else(|| "missing xref range".to_string())?;
    let mut parts = range_line.split_whitespace();
    let first: usize = parts
        .next()
        .ok_or("missing xref start")?
        .parse()
        .map_err(|_| "invalid xref start")?;
    let count: usize = parts
        .next()
        .ok_or("missing xref count")?
        .parse()
        .map_err(|_| "invalid xref count")?;
    if first != 0 || count < 4 {
        return Err(format!("unexpected xref range {first} {count}"));
    }
    let mut offsets = Vec::with_capacity(count);
    for line in lines.take(count) {
        if line.len() < 18 {
            return Err("truncated xref entry".to_string());
        }
        let off: usize = line[..10]
            .parse()
            .map_err(|_| "invalid xref offset".to_string())?;
        offsets.push(off);
    }
    if offsets.len() != count {
        return Err("xref count mismatch".to_string());
    }
    // extract each indirect object's inner body between "<id> 0 obj\n" and "\nendobj\n"
    let mut objects = Vec::with_capacity(count);
    objects.push(Vec::new());
    for (id, &start) in offsets.iter().enumerate().skip(1) {
        let prefix = format!("{id} 0 obj\n");
        let tail = bytes
            .get(start..)
            .filter(|t| t.starts_with(prefix.as_bytes()))
            .ok_or_else(|| format!("object {id} header mismatch"))?;
        let after_hdr = &tail[prefix.len()..];
        let end = after_hdr
            .windows(b"\nendobj\n".len())
            .position(|w| w == b"\nendobj\n")
            .ok_or_else(|| format!("object {id} missing endobj"))?;
        objects.push(after_hdr[..end].to_vec());
    }
    let pages_text =
        std::str::from_utf8(&objects[2]).map_err(|_| "non-utf8 pages object".to_string())?;
    let count_at = pages_text
        .find("/Count ")
        .ok_or_else(|| "pages object missing /Count".to_string())?;
    let page_count: usize = pages_text[count_at + "/Count ".len()..]
        .split_whitespace()
        .next()
        .ok_or("missing /Count value")?
        .parse()
        .map_err(|_| "invalid /Count value")?;
    if 3 + page_count * 3 > objects.len() - 1 {
        return Err("pdf missing page objects".to_string());
    }
    let mut page_boxes = Vec::with_capacity(page_count);
    for i in 0..page_count {
        let page_str = std::str::from_utf8(&objects[6 + i * 3])
            .map_err(|_| format!("non-utf8 page {i} object"))?;
        let mb_at = page_str
            .find("/MediaBox [")
            .ok_or_else(|| format!("page {i} missing /MediaBox"))?
            + "/MediaBox [".len();
        let mb_end = page_str[mb_at..]
            .find(']')
            .ok_or_else(|| format!("page {i} unclosed /MediaBox"))?;
        let nums: Vec<f32> = page_str[mb_at..mb_at + mb_end]
            .split_whitespace()
            .map(|s| {
                s.parse::<f32>()
                    .map_err(|_| "bad MediaBox float".to_string())
            })
            .collect::<Result<_, _>>()?;
        if nums.len() != 4 {
            return Err("MediaBox must contain 4 numbers".to_string());
        }
        page_boxes.push([nums[0], nums[1], nums[2], nums[3]]);
    }
    Ok(ParsedPdf {
        objects,
        page_count,
        page_boxes,
    })
}

fn write_pdf_string(out: &mut Vec<u8>, text: &str) {
    if text.is_ascii() {
        out.push(b'(');
        for byte in text.bytes() {
            match byte {
                b'\\' | b'(' | b')' => {
                    out.push(b'\\');
                    out.push(byte);
                }
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x20..=0x7e => out.push(byte),
                _ => out.push(b' '),
            }
        }
        out.push(b')');
    } else {
        out.extend_from_slice(b"<FEFF");
        for unit in text.encode_utf16() {
            let _ = write!(out, "{unit:04X}");
        }
        out.push(b'>');
    }
}

fn map_a11y_position(
    bounds: Option<[f32; 4]>,
    page_boxes: &[[f32; 4]],
    print_options: Option<&PrintOptions>,
) -> (usize, f32) {
    let page_count = page_boxes.len().max(1);
    let Some([_, y_css, _, _]) = bounds else {
        let top_h = page_boxes.first().map_or(792.0, |b| b[3]);
        return (0, top_h);
    };
    let y_css = if y_css.is_finite() && y_css > 0.0 {
        y_css
    } else {
        0.0
    };
    let scale = print_options.map_or(1.0, |o| o.scale.clamp(0.1, 2.0));
    let margins = print_options.map_or([36.0; 4], |o| o.margins_pt);
    let mut rem_css = y_css;
    for (idx, box_pt) in page_boxes.iter().enumerate() {
        let paper_h = box_pt[3].max(1.0);
        let printable_h_pt = (paper_h - margins[0] - margins[2]).max(1.0);
        let page_css_h = (printable_h_pt * (96.0 / 72.0) / scale).max(1.0);
        if rem_css < page_css_h || idx + 1 == page_count {
            let y_in_page_pt = (rem_css * scale * (72.0 / 96.0)).clamp(0.0, printable_h_pt);
            let pdf_y = (paper_h - margins[0] - y_in_page_pt).clamp(0.0, paper_h);
            return (idx, pdf_y);
        }
        rem_css -= page_css_h;
    }
    (page_count - 1, page_boxes[page_count - 1][3])
}

fn a11y_children_indices(nodes: &[A11yNode], idx: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut cur = nodes.get(idx).and_then(|n| n.first_child);
    let mut guard = 0usize;
    while let Some(child_idx) = cur {
        if child_idx >= nodes.len() || guard > nodes.len() {
            break;
        }
        out.push(child_idx);
        cur = nodes[child_idx].next_sibling;
        guard += 1;
    }
    out
}

fn pdf_tag_for_role(role: &str, heading_level: Option<u8>) -> Option<&'static str> {
    match role {
        "heading" => Some(match heading_level.unwrap_or(1).clamp(1, 6) {
            1 => "H1",
            2 => "H2",
            3 => "H3",
            4 => "H4",
            5 => "H5",
            _ => "H6",
        }),
        "img" | "image" | "figure" | "graphics-document" | "svg" => Some("Figure"),
        "list" => Some("L"),
        "listitem" => Some("LI"),
        "link" => Some("Link"),
        "table" => Some("Table"),
        "row" => Some("TR"),
        "columnheader" | "rowheader" => Some("TH"),
        "cell" | "gridcell" => Some("TD"),
        "main" | "navigation" | "banner" | "contentinfo" | "complementary" | "region" => {
            Some("Sect")
        }
        "article" => Some("Art"),
        "blockquote" => Some("BlockQuote"),
        "code" => Some("Code"),
        "caption" => Some("Caption"),
        "paragraph" | "text" | "statictext" | "label" => Some("P"),
        "form" | "button" | "checkbox" | "textbox" | "combobox" | "radio" | "slider" | "switch" => {
            Some("Form")
        }
        _ => None,
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn build_tag_elements(
    nodes: &[A11yNode],
    idx: usize,
    page_boxes: &[[f32; 4]],
    print_options: Option<&PrintOptions>,
    page_mcids: &mut [usize],
    depth: usize,
) -> Vec<TagElement> {
    if idx >= nodes.len() || depth > 64 {
        return Vec::new();
    }
    let node = &nodes[idx];
    let child_indices = a11y_children_indices(nodes, idx);
    let mut children = Vec::new();
    for child_idx in child_indices {
        children.extend(build_tag_elements(
            nodes,
            child_idx,
            page_boxes,
            print_options,
            page_mcids,
            depth + 1,
        ));
    }
    let role = node.role.as_str();
    if role == "document" {
        return children;
    }
    let trimmed_name = node.name.trim();
    let trimmed_val = node
        .value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let (page_idx, y_pt) = map_a11y_position(node.bounds, page_boxes, print_options);

    if let Some(tag) = pdf_tag_for_role(role, node.heading_level) {
        let is_heading = role == "heading";
        let is_figure = tag == "Figure";
        let text = if !trimmed_name.is_empty() {
            Some(trimmed_name.to_string())
        } else {
            trimmed_val.map(str::to_string)
        };
        if !is_figure && !is_heading && text.is_none() && children.is_empty() {
            return Vec::new();
        }
        let mcid = if children.is_empty() {
            let id = page_mcids[page_idx];
            page_mcids[page_idx] += 1;
            Some(id)
        } else {
            None
        };
        return vec![TagElement {
            tag,
            title: is_heading.then(|| text.clone()).flatten(),
            alt: is_figure.then(|| {
                if trimmed_name.is_empty() {
                    String::new()
                } else {
                    trimmed_name.to_string()
                }
            }),
            actual_text: (!is_figure).then_some(text).flatten(),
            page_idx,
            y_pt,
            heading_level: is_heading.then(|| node.heading_level.unwrap_or(1).clamp(1, 6)),
            mcid,
            children,
        }];
    }

    // generic containers pass children up, or become /P when they carry leaf text
    if !children.is_empty() {
        return children;
    }
    if !trimmed_name.is_empty() {
        let mcid = page_mcids[page_idx];
        page_mcids[page_idx] += 1;
        return vec![TagElement {
            tag: "P",
            title: None,
            alt: None,
            actual_text: Some(trimmed_name.to_string()),
            page_idx,
            y_pt,
            heading_level: None,
            mcid: Some(mcid),
            children: Vec::new(),
        }];
    }
    Vec::new()
}

fn collect_headings(elements: &[TagElement], out: &mut Vec<(u8, String, usize, f32)>) {
    for elem in elements {
        if let Some(level) = elem.heading_level {
            let label = elem
                .title
                .as_deref()
                .or(elem.actual_text.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(title) = label {
                out.push((level, title.to_string(), 6 + elem.page_idx * 3, elem.y_pt));
            }
        }
        collect_headings(&elem.children, out);
    }
}

fn build_outline_tree(headings: &[(u8, String, usize, f32)]) -> Vec<OutlineEntry> {
    let mut roots: Vec<OutlineEntry> = Vec::new();
    // track path of indices into nested children vectors and each node's heading level
    let mut stack: Vec<(u8, usize)> = Vec::new();
    for (level, title, page_obj, y_pt) in headings {
        let entry = OutlineEntry {
            title: title.clone(),
            page_obj: *page_obj,
            y_pt: *y_pt,
            children: Vec::new(),
        };
        while let Some(&(top_level, _)) = stack.last() {
            if top_level < *level {
                break;
            }
            stack.pop();
        }
        if stack.is_empty() {
            let idx = roots.len();
            roots.push(entry);
            stack.push((*level, idx));
        } else {
            let mut cur = &mut roots[stack[0].1];
            for &(_, idx) in &stack[1..] {
                cur = &mut cur.children[idx];
            }
            let idx = cur.children.len();
            cur.children.push(entry);
            stack.push((*level, idx));
        }
    }
    roots
}

fn count_outline_nodes(entries: &[OutlineEntry]) -> usize {
    entries
        .iter()
        .map(|e| 1 + count_outline_nodes(&e.children))
        .sum()
}

#[cfg_attr(debug_assertions, inline(never))]
fn emit_struct_elem(
    elem: &TagElement,
    parent_obj: usize,
    objects: &mut Vec<Vec<u8>>,
    parent_tree: &mut [Vec<usize>],
    page_marked: &mut [Vec<(&'static str, usize)>],
) -> usize {
    let my_id = objects.len();
    objects.push(Vec::new());
    let mut child_ids = Vec::with_capacity(elem.children.len());
    for child in &elem.children {
        child_ids.push(emit_struct_elem(
            child,
            my_id,
            objects,
            parent_tree,
            page_marked,
        ));
    }
    let page_obj = 6 + elem.page_idx * 3;
    let mut body = Vec::with_capacity(128);
    let _ = write!(
        body,
        "<< /Type /StructElem /S /{} /P {parent_obj} 0 R",
        elem.tag
    );
    if let Some(title) = elem.title.as_deref() {
        body.extend_from_slice(b" /T ");
        write_pdf_string(&mut body, title);
    }
    if let Some(alt) = elem.alt.as_deref() {
        body.extend_from_slice(b" /Alt ");
        write_pdf_string(&mut body, alt);
    }
    if let Some(actual) = elem.actual_text.as_deref() {
        body.extend_from_slice(b" /ActualText ");
        write_pdf_string(&mut body, actual);
    }
    if let Some(mcid) = elem.mcid {
        let _ = write!(body, " /Pg {page_obj} 0 R /K {mcid}");
        if elem.page_idx < parent_tree.len() {
            parent_tree[elem.page_idx].push(my_id);
            page_marked[elem.page_idx].push((elem.tag, mcid));
        }
    } else if !child_ids.is_empty() {
        body.extend_from_slice(b" /K [");
        for cid in child_ids {
            let _ = write!(body, " {cid} 0 R");
        }
        body.extend_from_slice(b" ]");
    }
    body.extend_from_slice(b" >>");
    objects[my_id] = body;
    my_id
}

#[cfg_attr(debug_assertions, inline(never))]
fn emit_outline_level(
    entries: &[OutlineEntry],
    parent_id: usize,
    objects: &mut Vec<Vec<u8>>,
) -> Option<(usize, usize)> {
    if entries.is_empty() {
        return None;
    }
    // reserve sibling ids first so /Prev and /Next links are known before writing
    let mut ids = Vec::with_capacity(entries.len());
    for _ in entries {
        ids.push(objects.len());
        objects.push(Vec::new());
    }
    for (idx, entry) in entries.iter().enumerate() {
        let my_id = ids[idx];
        let child_span = emit_outline_level(&entry.children, my_id, objects);
        let child_count = count_outline_nodes(&entry.children);
        let mut body = Vec::with_capacity(128);
        body.extend_from_slice(b"<< /Title ");
        write_pdf_string(&mut body, &entry.title);
        let _ = write!(body, " /Parent {parent_id} 0 R");
        if idx > 0 {
            let _ = write!(body, " /Prev {} 0 R", ids[idx - 1]);
        }
        if idx + 1 < ids.len() {
            let _ = write!(body, " /Next {} 0 R", ids[idx + 1]);
        }
        if let Some((first_c, last_c)) = child_span {
            let _ = write!(
                body,
                " /First {first_c} 0 R /Last {last_c} 0 R /Count {child_count}"
            );
        }
        let _ = write!(
            body,
            " /Dest [ {} 0 R /XYZ 0 {:.2} null ] >>",
            entry.page_obj, entry.y_pt
        );
        objects[my_id] = body;
    }
    Some((ids[0], *ids.last().unwrap()))
}

#[cfg_attr(debug_assertions, inline(never))]
fn rewrite_page_streams_and_dicts(
    parsed: &mut ParsedPdf,
    page_marked: &[Vec<(&'static str, usize)>],
) -> Result<(), String> {
    for (page_idx, marked) in page_marked.iter().enumerate() {
        let content_id = 5 + page_idx * 3;
        let page_id = 6 + page_idx * 3;
        let raw_content = &parsed.objects[content_id];
        let stream_at = raw_content
            .windows(b"stream\n".len())
            .position(|w| w == b"stream\n")
            .ok_or_else(|| format!("page {page_idx} content stream missing stream"))?;
        let dict = std::str::from_utf8(&raw_content[..stream_at])
            .map_err(|_| "non-utf8 content dict".to_string())?;
        let len_at = dict
            .find("/Length ")
            .ok_or_else(|| "content stream missing /Length".to_string())?;
        let len: usize = dict[len_at + "/Length ".len()..]
            .split_whitespace()
            .next()
            .ok_or("empty content /Length")?
            .parse()
            .map_err(|_| "bad content /Length")?;
        let start = stream_at + b"stream\n".len();
        let compressed = raw_content
            .get(start..start + len)
            .ok_or_else(|| "truncated content stream".to_string())?;
        let orig = zlib_decompress(compressed, 256 * 1024)
            .map_err(|e| format!("content stream decompress failed: {e}"))?;
        let orig_str =
            String::from_utf8(orig).map_err(|_| "non-utf8 page content stream".to_string())?;
        let mut updated = String::with_capacity(orig_str.len() + marked.len() * 32 + 48);
        updated.push_str("/Artifact << /Type /Pagination >> BDC\n");
        updated.push_str(&orig_str);
        if !orig_str.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str("EMC\n");
        for &(tag, mcid) in marked {
            let _ = std::fmt::Write::write_fmt(
                &mut updated,
                format_args!("/{tag} << /MCID {mcid} >> BDC\nEMC\n"),
            );
        }
        let recompressed = zlib_compress(updated.as_bytes());
        let mut new_content = Vec::with_capacity(recompressed.len() + 64);
        let _ = write!(
            new_content,
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            recompressed.len()
        );
        new_content.extend_from_slice(&recompressed);
        new_content.extend_from_slice(b"\nendstream");
        parsed.objects[content_id] = new_content;

        let page_str = std::str::from_utf8(&parsed.objects[page_id])
            .map_err(|_| "non-utf8 page dict".to_string())?;
        let trimmed = page_str.trim_end();
        let prefix = trimmed
            .strip_suffix(">>")
            .ok_or_else(|| "malformed page dict".to_string())?;
        parsed.objects[page_id] =
            format!("{prefix} /StructParents {page_idx} /Tabs /S >>").into_bytes();
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn serialize_pdf_objects(objects: &[Vec<u8>]) -> Vec<u8> {
    let total_objects = objects.len() - 1;
    let mut out = Vec::with_capacity(4096 + total_objects * 128);
    let mut offsets = vec![0usize; objects.len()];
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    for (id, body) in objects.iter().enumerate().skip(1) {
        offsets[id] = out.len();
        let _ = writeln!(out, "{id} 0 obj");
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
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
    out
}

// injects pdf/ua /StructTreeRoot, marked content sequences, and /Outlines bookmarks into a pdf 1.4
#[cfg_attr(debug_assertions, inline(never))]
pub fn tag_pdf_bytes(
    pdf: &[u8],
    accessibility: Option<&AccessibilitySnapshot>,
    ua: &PdfUaOptions,
    print_options: Option<&PrintOptions>,
) -> Result<Vec<u8>, String> {
    if !ua.tagged && !ua.document_outline {
        return Ok(pdf.to_vec());
    }
    let mut parsed = parse_base_pdf(pdf)?;
    let page_count = parsed.page_count;
    let mut page_mcids = vec![0usize; page_count];
    let elements = match accessibility {
        Some(snap) if !snap.nodes.is_empty() => build_tag_elements(
            &snap.nodes,
            0,
            &parsed.page_boxes,
            print_options,
            &mut page_mcids,
            0,
        ),
        _ => Vec::new(),
    };
    let doc_title = accessibility
        .map(|s| s.title.trim())
        .filter(|t| !t.is_empty())
        .unwrap_or("Document");
    let lang = if ua.language.trim().is_empty() {
        "en-US"
    } else {
        ua.language.trim()
    };

    let mut struct_root_id: Option<usize> = None;
    if ua.tagged {
        let root_id = parsed.objects.len();
        parsed.objects.push(Vec::new());
        let parent_tree_id = parsed.objects.len();
        parsed.objects.push(Vec::new());
        let doc_elem_id = parsed.objects.len();
        parsed.objects.push(Vec::new());

        let mut parent_tree: Vec<Vec<usize>> = vec![Vec::new(); page_count];
        let mut page_marked: Vec<Vec<(&'static str, usize)>> = vec![Vec::new(); page_count];
        let mut child_ids = Vec::with_capacity(elements.len());
        for elem in &elements {
            child_ids.push(emit_struct_elem(
                elem,
                doc_elem_id,
                &mut parsed.objects,
                &mut parent_tree,
                &mut page_marked,
            ));
        }

        let mut doc_body = Vec::with_capacity(128);
        let _ = write!(
            doc_body,
            "<< /Type /StructElem /S /Document /P {root_id} 0 R /T "
        );
        write_pdf_string(&mut doc_body, doc_title);
        doc_body.extend_from_slice(b" /Lang ");
        write_pdf_string(&mut doc_body, lang);
        doc_body.extend_from_slice(b" /K [");
        for cid in &child_ids {
            let _ = write!(doc_body, " {cid} 0 R");
        }
        doc_body.extend_from_slice(b" ] >>");
        parsed.objects[doc_elem_id] = doc_body;

        let mut pt_body = Vec::with_capacity(64);
        pt_body.extend_from_slice(b"<< /Nums [");
        for (page_idx, refs) in parent_tree.iter().enumerate() {
            let _ = write!(pt_body, " {page_idx} [");
            for &obj_id in refs {
                let _ = write!(pt_body, " {obj_id} 0 R");
            }
            pt_body.extend_from_slice(b" ]");
        }
        pt_body.extend_from_slice(b" ] >>");
        parsed.objects[parent_tree_id] = pt_body;

        parsed.objects[root_id] = format!(
            "<< /Type /StructTreeRoot /K [ {doc_elem_id} 0 R ] /ParentTree {parent_tree_id} 0 R /ParentTreeNextKey {page_count} /RoleMap << /H1 /H1 /H2 /H2 /H3 /H3 /H4 /H4 /H5 /H5 /H6 /H6 /P /P /Figure /Figure /L /L /LI /LI /Link /Link /Table /Table /TR /TR /TH /TH /TD /TD /Sect /Sect /Art /Art /BlockQuote /BlockQuote /Code /Code /Caption /Caption /Form /Form >> >>"
        )
        .into_bytes();

        rewrite_page_streams_and_dicts(&mut parsed, &page_marked)?;
        struct_root_id = Some(root_id);
    }

    let mut outlines_id: Option<usize> = None;
    if ua.document_outline {
        let mut headings = Vec::new();
        collect_headings(&elements, &mut headings);
        if !headings.is_empty() {
            let tree = build_outline_tree(&headings);
            let total_count = count_outline_nodes(&tree);
            let root_id = parsed.objects.len();
            parsed.objects.push(Vec::new());
            if let Some((first_id, last_id)) =
                emit_outline_level(&tree, root_id, &mut parsed.objects)
            {
                parsed.objects[root_id] = format!(
                    "<< /Type /Outlines /First {first_id} 0 R /Last {last_id} 0 R /Count {total_count} >>"
                )
                .into_bytes();
                outlines_id = Some(root_id);
            }
        }
    }

    let mut catalog = Vec::with_capacity(160);
    catalog.extend_from_slice(b"<< /Type /Catalog /Pages 2 0 R /Lang ");
    write_pdf_string(&mut catalog, lang);
    catalog.extend_from_slice(b" /ViewerPreferences << /DisplayDocTitle true >>");
    if let Some(root_id) = struct_root_id {
        let _ = write!(
            catalog,
            " /MarkInfo << /Marked true >> /StructTreeRoot {root_id} 0 R"
        );
    }
    if let Some(out_id) = outlines_id {
        let _ = write!(catalog, " /Outlines {out_id} 0 R /PageMode /UseOutlines");
    }
    catalog.extend_from_slice(b" >>");
    parsed.objects[1] = catalog;

    Ok(serialize_pdf_objects(&parsed.objects))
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
        let c_bytes = zlib_decompress(c_compressed, 256 * 1024)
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
    use ceri_engine::{Browser, EngineHost, PrintOptions, PrintPage, ResourceBundle, Size};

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
        // the picture is the whole sheet, and the page starts inside its margins
        assert_eq!(summary.image_sizes[0], (792, 612));
        let px = |x: usize, y: usize| {
            let at = (y * 792 + x) * 3;
            &summary.decompressed_images[0][at..at + 3]
        };
        assert_eq!(px(50, 100), [255, 255, 255]);
        assert_eq!(px(100, 68), [255, 255, 255]);
        assert_eq!(px(58, 76), [0x10, 0xaa, 0x40]);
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

    #[test]
    fn tagged_pdf_ua_emits_struct_tree_alt_text_marked_content_and_hierarchical_outlines() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                r#"<!doctype html><html><head><title>Accessibility Guide</title><style>
                    body { margin: 0; font-family: sans-serif; }
                    .spacer { height: 900px; }
                </style></head><body>
                <main>
                    <h1>Chapter One</h1>
                    <p>Introductory paragraph text.</p>
                    <img src="/logo.png" alt="Ceri engine emblem">
                    <h2>Section 1.1</h2>
                    <ul><li>First bullet</li><li>Second bullet</li></ul>
                    <a href="https://example.invalid">Reference link</a>
                    <div class="spacer"></div>
                    <h1>Chapter Two (Résumé)</h1>
                    <p>Second page summary.</p>
                </main>
                </body></html>"#
                    .as_bytes()
                    .to_vec(),
            )
            .expect("insert html");
        let mut host = EngineHost::new(
            Browser::new(resources),
            Size {
                width: 800.0,
                height: 600.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("navigate");
        let opts = PrintOptions {
            dpi: 96.0,
            ..PrintOptions::a4()
        };
        let doc = host.render_print_pages(opts).expect("render print pages");
        let snap = host
            .accessibility_snapshot()
            .expect("accessibility snapshot");
        let tagged = encode_tagged_pdf(&doc, Some(&snap), &PdfUaOptions::default())
            .expect("encode tagged pdf/ua");

        let summary = validate_pdf_structure(&tagged).expect("valid pdf 1.4 xref and streams");
        assert!(summary.page_count >= 2, "expected multi-page pdf");
        assert!(
            summary.object_count > 3 + summary.page_count * 3,
            "expected appended struct tree and outlines objects"
        );
        let text = String::from_utf8_lossy(&tagged);
        assert!(text.contains("/MarkInfo << /Marked true >>"));
        assert!(text.contains("/ViewerPreferences << /DisplayDocTitle true >>"));
        assert!(text.contains("/Lang (en-US)"));
        assert!(text.contains("/StructTreeRoot "));
        assert!(text.contains("/Type /StructTreeRoot"));
        assert!(text.contains("/ParentTree "));
        assert!(text.contains("/RoleMap <<"));
        assert!(text.contains("/S /Document"));
        assert!(text.contains("/S /H1"));
        assert!(text.contains("/S /H2"));
        assert!(text.contains("/S /P"));
        assert!(text.contains("/S /Figure"));
        assert!(text.contains("/Alt (Ceri engine emblem)"));
        assert!(text.contains("/ActualText (Introductory paragraph text.)"));
        assert!(text.contains("/S /L"));
        assert!(text.contains("/S /LI"));
        assert!(text.contains("/S /Link"));
        assert!(text.contains("/StructParents 0 /Tabs /S"));
        assert!(text.contains("/StructParents 1 /Tabs /S"));
        // outlines tree contains nested h1 -> h2 hierarchy and utf-16be heading
        assert!(text.contains("/Outlines "));
        assert!(text.contains("/PageMode /UseOutlines"));
        assert!(text.contains("/Type /Outlines"));
        assert!(text.contains("/Title (Chapter One)"));
        assert!(text.contains("/Title (Section 1.1)"));
        assert!(text.contains("/Title <FEFF"));
        assert!(text.contains("/Dest [ 6 0 R /XYZ 0 "));
        assert!(text.contains("/Dest [ 9 0 R /XYZ 0 "));
        // page 0 content stream wraps raster draw in /Artifact and emits marked content sequences
        assert!(summary.decompressed_contents[0].contains("/Artifact << /Type /Pagination >> BDC"));
        assert!(summary.decompressed_contents[0].contains("/H1 << /MCID "));
        assert!(summary.decompressed_contents[0].contains("/Figure << /MCID "));

        // disabling outline omits /Outlines while preserving /StructTreeRoot
        let no_outline = encode_tagged_pdf(
            &doc,
            Some(&snap),
            &PdfUaOptions {
                tagged: true,
                document_outline: false,
                language: "fr".to_string(),
            },
        )
        .expect("tagged without outline");
        let no_outline_text = String::from_utf8_lossy(&no_outline);
        assert!(no_outline_text.contains("/StructTreeRoot "));
        assert!(no_outline_text.contains("/Lang (fr)"));
        assert!(!no_outline_text.contains("/Type /Outlines"));
    }
}
