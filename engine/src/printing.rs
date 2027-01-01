// a page as it stood when it was asked to be printed, laid out anew for every choice of paper

use crate::css::{Color, LayerImage, PageDefaults, StyleState, Stylesheet};
use crate::dom::{Document, NodeId};
use crate::font::FontSet;
use crate::host::{PressedPage, PrintOptions, PrintPage};
use crate::image::Image;
use crate::layout::{ImageLayer, LayoutBox, LayoutDocument, Paged, ProseSpan, Size};
use crate::navigation::AppUrl;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

const PT_TO_PX: f32 = 96.0 / 72.0;
// text is spaced for the paper, whatever the page is then drawn at
const LAYOUT_DPI: f32 = 600.0;
// the smallest margin that has room for the line in it
const HEADER_ROOM_PT: f32 = 24.0;
const MOST_ROW_PIXELS: usize = 32_000_000;
// a page of a pdf comes in one piece, which this keeps under 60 million bytes
const MOST_PRESSED_PIXELS: f32 = 19_500_000.0;

pub(crate) struct PrintSource {
    pub(crate) document: Document,
    pub(crate) stylesheet: Rc<Stylesheet>,
    pub(crate) state: StyleState,
    pub(crate) fonts: Rc<FontSet>,
    pub(crate) url: String,
    pub(crate) base: AppUrl,
    // the picture each img shows, and the decoded pictures by their urls
    pub(crate) pictures: BTreeMap<NodeId, String>,
    pub(crate) images: crate::hashing::HashMap<String, Option<Arc<Image>>>,
    // what canvases, videos and frames show
    pub(crate) layers: Vec<ImageLayer>,
    pub(crate) selection: Vec<ProseSpan>,
}

pub struct PrintJob {
    source: PrintSource,
    laid: Option<Laid>,
}

struct Laid {
    pages: Paged,
    options: PrintOptions,
    scale: f32,
    // the date of the header, none without headers
    header: Option<String>,
    exact: BTreeSet<NodeId>,
    // the page painted last, whose rows are asked for one after another
    open: RefCell<Option<(usize, Rc<LayoutDocument>)>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrintLayout {
    // the width and height of each page in points
    pub sheets: Vec<(f32, f32)>,
    pub scale: f32,
    // what the page decides by its @page rules
    pub decides_size: bool,
    pub decides_orientation: bool,
    pub decides_margins: bool,
}

impl PrintJob {
    pub(crate) fn new(source: PrintSource) -> Self {
        Self { source, laid: None }
    }

    pub fn title(&self) -> String {
        self.source.document.title().unwrap_or_default()
    }

    pub fn url(&self) -> &str {
        &self.source.url
    }

    pub fn has_selection(&self) -> bool {
        !self.source.selection.is_empty()
    }

    // lays the page out for the paper; a header is the date it shows, beside the title, the
    // address and the page numbers
    pub fn lay_out(
        &mut self,
        options: PrintOptions,
        header: Option<String>,
    ) -> Result<PrintLayout, String> {
        options.validate()?;
        self.laid = None;
        let _print = crate::css::use_print_media(true);
        let source = &self.source;
        let selected;
        let document = if options.selection_only && self.has_selection() {
            selected = only_selected(&source.document, &source.selection);
            &selected
        } else {
            &source.document
        };
        let (width, height) = options.effective_page_size_pt();
        let mut defaults = PageDefaults {
            size: Size {
                width: width * PT_TO_PX,
                height: height * PT_TO_PX,
            },
            margin: options.margins_pt.map(|margin| margin * PT_TO_PX),
            scale: options.scale,
        };
        let paged = |defaults: &PageDefaults| {
            let _fonts =
                crate::font::use_fonts(source.fonts.clone(), LAYOUT_DPI / 96.0 * defaults.scale);
            crate::layout::paged(
                document,
                &source.stylesheet,
                defaults,
                &source.state,
                options.max_pages,
            )
        };
        let mut pages = paged(&defaults);
        if options.fit && pages.excess > 1.005 {
            defaults.scale = (defaults.scale / pages.excess).max(0.1);
            pages = paged(&defaults);
        }
        let exact = if options.print_background {
            BTreeSet::new()
        } else {
            self.exact_colors(document)
        };
        let decides = source.stylesheet.page_decides(&source.state);
        let to_pt = defaults.scale / PT_TO_PX;
        let layout = PrintLayout {
            sheets: (0..pages.len())
                .map(|page| {
                    let size = pages.sheet(page).size;
                    (size.width * to_pt, size.height * to_pt)
                })
                .collect(),
            scale: defaults.scale,
            decides_size: decides.size,
            decides_orientation: decides.orientation,
            decides_margins: decides.margins,
        };
        self.laid = Some(Laid {
            pages,
            options,
            scale: defaults.scale,
            header,
            exact,
            open: RefCell::default(),
        });
        Ok(layout)
    }

    // the elements that keep their backgrounds, as print-color-adjust: exact asks for them or for
    // what they are in
    fn exact_colors(&self, document: &Document) -> BTreeSet<NodeId> {
        let _styles = crate::css::memoize_styles();
        let PrintSource {
            stylesheet, state, ..
        } = &self.source;
        let mut exact = BTreeSet::new();
        let mut ahead = vec![(document.root(), false)];
        while let Some((node, around)) = ahead.pop() {
            let own = stylesheet.declared_word(document, node, "print-color-adjust", state);
            let keeps = own.map_or(around, |own| own == "exact");
            if keeps {
                exact.insert(node);
            }
            let inside = document.flat_children(node);
            ahead.extend(inside.iter().map(|&child| (child, keeps)));
        }
        exact
    }

    // rows of a page at so many dots per inch; the height the page has then comes with them
    pub fn paint(&self, page: usize, dpi: f32, rows: Range<u32>) -> Result<PrintPage, String> {
        let laid = self.laid.as_ref().ok_or("the page is not laid out")?;
        if page >= laid.pages.len() {
            return Err(format!("there is no page {page}"));
        }
        if !dpi.is_finite() || !(10.0..=1200.0).contains(&dpi) {
            return Err(format!("invalid print resolution {dpi}"));
        }
        let sheet = laid.pages.sheet(page).size;
        let scale = dpi / 96.0 * laid.scale;
        let pixels = |length: f32| (length * scale).round().max(1.0) as u32;
        let (width, height) = (pixels(sheet.width), pixels(sheet.height));
        let rows = rows.start.min(height)..rows.end.min(height);
        if rows.is_empty() || width as usize * rows.len() > MOST_ROW_PIXELS {
            return Err(format!("invalid print rows {rows:?} of {width}x{height}"));
        }
        let _print = crate::css::use_print_media(true);
        let layout = self.open_page(laid, page);
        let _fonts = crate::font::use_fonts(self.source.fonts.clone(), scale);
        let mut canvas = crate::paint::paint_rows(
            &layout,
            &self.source.layers,
            scale,
            rows.clone(),
            Color::WHITE,
        );
        if let Some(date) = &laid.header {
            self.paint_header(laid, page, date, dpi / 96.0, rows, &mut canvas);
        }
        let mut rgba = canvas.into_pixels();
        if laid.options.grayscale {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                let [red, green, blue] = [pixel[0], pixel[1], pixel[2]].map(u32::from);
                let gray = ((red * 299 + green * 587 + blue * 114 + 500) / 1000) as u8;
                pixel[..3].fill(gray);
            }
        }
        let to_pt = laid.scale / PT_TO_PX;
        Ok(PrintPage {
            width,
            height: (rgba.len() / 4 / width as usize) as u32,
            rgba,
            paper_size_pt: Some((sheet.width * to_pt, sheet.height * to_pt)),
            margins_pt: Some([0.0; 4]),
        })
    }

    // a whole page, compressed for a pdf; a poster is drawn as finely as its size allows
    pub fn press(&self, page: usize, dpi: f32) -> Result<PressedPage, String> {
        let laid = self.laid.as_ref().ok_or("the page is not laid out")?;
        if page >= laid.pages.len() {
            return Err(format!("there is no page {page}"));
        }
        let Size { width, height } = laid.pages.sheet(page).size;
        let inches = width * height * (laid.scale / 96.0).powi(2);
        let finest = (MOST_PRESSED_PIXELS / inches).sqrt();
        PressedPage::of(&self.paint(page, dpi.min(finest), 0..u32::MAX)?)
    }

    fn open_page(&self, laid: &Laid, page: usize) -> Rc<LayoutDocument> {
        if let Some((open, layout)) = &*laid.open.borrow()
            && *open == page
        {
            return layout.clone();
        }
        let mut layout = laid.pages.page(page);
        if !laid.options.print_background {
            layout.root.background = Color::WHITE;
            for child in &mut layout.root.children {
                save_ink(Rc::make_mut(child), &laid.exact);
            }
        }
        layout.images = self.images_of(&layout);
        let layout = Rc::new(layout);
        laid.open.replace(Some((page, layout.clone())));
        layout
    }

    fn images_of(&self, layout: &LayoutDocument) -> Vec<ImageLayer> {
        let source = &self.source;
        let mut sources = Vec::new();
        crate::navigation::collect_image_sources(&layout.root, &mut sources);
        sources
            .into_iter()
            .filter_map(|(element, background)| {
                let named = background.and_then(crate::image::image_source_url);
                let reference = match background {
                    Some(_) => named.as_deref()?,
                    None => source.pictures.get(&element.node)?,
                };
                let key = crate::script::image_key(&source.base, reference)?;
                let image = match source.images.get(&key) {
                    Some(image) => image.clone()?,
                    // a picture only the printed page shows, that its style holds
                    None => {
                        let (kind, bytes) = crate::image::decode_data_url(&key)?;
                        Arc::new(crate::image::decode_image(&bytes, &kind).ok()?)
                    }
                };
                Some(ImageLayer {
                    node: element.node,
                    image,
                    background,
                    captions: None,
                })
            })
            .collect()
    }

    // the date and title above the page, its address and number below it, in margins with room
    fn paint_header(
        &self,
        laid: &Laid,
        page: usize,
        date: &str,
        scale: f32,
        rows: Range<u32>,
        canvas: &mut crate::paint::Canvas,
    ) {
        let sheet = laid.pages.sheet(page);
        let room = HEADER_ROOM_PT * PT_TO_PX;
        let height = sheet.size.height * laid.scale;
        let (first, last) = (rows.start as f32 / scale, rows.end as f32 / scale);
        let above = sheet.margin[0] * laid.scale >= room - 0.01 && first < room;
        let below = sheet.margin[2] * laid.scale >= room - 0.01 && last > height - room;
        if !above && !below {
            return;
        }
        let line = |place: &str, left: &str, right: &str| {
            format!(
                r#"<div style="{place}: 8pt"><span>{}</span><b>{}</b></div>"#,
                escaped(left),
                escaped(right),
            )
        };
        let mut markup = String::new();
        if above {
            markup += &line("top", date, &self.title());
        }
        if below {
            let number = format!("{}/{}", page + 1, laid.pages.len());
            markup += &line("bottom", self.url(), &number);
        }
        let Ok(document) = Document::parse(&markup) else {
            return;
        };
        let (style, _) = Stylesheet::parse_recovering(
            "div { position: absolute; left: 18pt; right: 18pt; display: flex; gap: 12pt; \
             justify-content: space-between; font: 8pt/12pt sans-serif; color: #000 } \
             span, b { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; \
             font-weight: 400; min-width: 24pt }",
        );
        let viewport = Size {
            width: sheet.size.width * laid.scale,
            height,
        };
        let state = StyleState {
            viewport_width: viewport.width,
            viewport_height: viewport.height,
            ..StyleState::default()
        };
        let _fonts = crate::font::use_fonts(self.source.fonts.clone(), LAYOUT_DPI / 96.0);
        let layout = crate::layout::layout_with_state(&document, &style, viewport, &state);
        let _fonts = crate::font::use_fonts(self.source.fonts.clone(), scale);
        crate::paint::paint_rows_over(canvas, &layout, scale, rows);
    }
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;")
}

// white in place of the backgrounds, and text dark enough to be read on it
fn save_ink(layout: &mut LayoutBox, exact: &BTreeSet<NodeId>) {
    if !exact.contains(&layout.node) {
        if layout.background.alpha > 0 {
            layout.background = Color::WHITE;
        }
        layout
            .backgrounds
            .retain(|layer| layer.replaces || matches!(layer.image, LayerImage::None));
        layout.shadows.clear();
        layout.background_clip_text = false;
        for run in &mut layout.text {
            run.color = readable_on_white(run.color);
        }
    }
    for child in &mut layout.children {
        save_ink(Rc::make_mut(child), exact);
    }
}

// as chromium darkens text it prints without its background
fn readable_on_white(color: Color) -> Color {
    let channels = [color.red, color.green, color.blue].map(f32::from);
    let from_white: f32 = channels
        .iter()
        .map(|channel| (255.0 - channel).powi(2))
        .sum();
    if from_white > 65025.0 || color.alpha == 0 {
        return color;
    }
    let most = channels.iter().copied().fold(0.0, f32::max) / 255.0;
    let share = ((most - 0.33) / most).max(0.0);
    let share = if most == 1.0 && channels == [255.0; 3] {
        84.0 / 255.0
    } else {
        share
    };
    let [red, green, blue] = channels.map(|channel| (channel * share).round() as u8);
    Color {
        red,
        green,
        blue,
        ..color
    }
}

// the document with what is not selected taken out of its body
fn only_selected(document: &Document, spans: &[ProseSpan]) -> Document {
    let mut kept = document.clone();
    let (Some(first), Some(last)) = (spans.first(), spans.last()) else {
        return kept;
    };
    let Some(body) = kept.body_of(kept.root()) else {
        return kept;
    };
    let around: BTreeSet<NodeId> = kept.ancestors(first.node).collect();
    let (mut seen_first, mut seen_last) = (false, false);
    let mut gone = Vec::new();
    let mut ahead = vec![body];
    while let Some(node) = ahead.pop() {
        if seen_last || !(seen_first || node == first.node || around.contains(&node)) {
            gone.push(node);
            continue;
        }
        seen_first |= node == first.node;
        seen_last |= node == last.node;
        ahead.extend(kept.children(node).iter().rev());
    }
    for (node, range) in [
        (last.node, 0..last.end),
        (first.node, first.start..usize::MAX),
    ] {
        if let Some(text) = kept.character_data(node) {
            let units = Vec::from_iter(text.encode_utf16());
            let end = range.end.min(units.len());
            let part = &units[range.start.min(end)..end];
            let part = String::from_utf16_lossy(part);
            kept.set_character_data(node, part);
        }
    }
    for node in gone {
        kept.remove(node);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::{Browser, ResourceBundle, ScriptDialogs};

    // keeps what a page hands over to be printed, with what it had logged by then
    #[derive(Default)]
    struct Kept(RefCell<Vec<PrintJob>>);

    impl ScriptDialogs for Kept {
        fn alert(&self, _: &str, _: &str) {}
        fn confirm(&self, _: &str, _: &str) -> bool {
            false
        }
        fn prompt(&self, _: &str, _: &str, _: &str) -> Option<String> {
            None
        }
        fn print(&self, job: PrintJob) {
            self.0.borrow_mut().push(job);
        }
    }

    fn open(html: &str) -> (Browser, Rc<Kept>) {
        let mut files = ResourceBundle::default();
        files
            .insert("/index.html", "text/html", html.as_bytes().to_vec())
            .expect("page");
        let kept = Rc::new(Kept::default());
        let mut browser = Browser::new(files).with_script_dialogs(kept.clone());
        browser.navigate("https://app.ceri.invalid/").expect("page");
        browser.advance_time(50).expect("time");
        (browser, kept)
    }

    fn job(html: &str) -> PrintJob {
        let (mut browser, kept) = open(html);
        browser.print().expect("print");
        kept.0.borrow_mut().pop().expect("a job")
    }

    // paper of 300 by 200 css pixels
    fn small() -> PrintOptions {
        PrintOptions {
            paper_width_pt: 225.0,
            paper_height_pt: 150.0,
            margins_pt: [30.0; 4],
            ..PrintOptions::default()
        }
    }

    fn whole(job: &PrintJob, page: usize) -> PrintPage {
        job.paint(page, 96.0, 0..u32::MAX).expect("a picture")
    }

    fn dot(page: &PrintPage, x: u32, y: u32) -> [u8; 3] {
        let at = ((y * page.width + x) * 4) as usize;
        [page.rgba[at], page.rgba[at + 1], page.rgba[at + 2]]
    }

    fn ink(page: &PrintPage, rows: Range<u32>) -> usize {
        let rows = (rows.start * page.width * 4) as usize..(rows.end * page.width * 4) as usize;
        let dots = page.rgba[rows].as_chunks::<4>().0.iter();
        dots.filter(|dot| dot[0] < 128).count()
    }

    #[test]
    fn margins_and_size_are_the_readers_where_the_page_sets_none() {
        let mut plain =
            job("<style>*{margin:0}div{height:500px;background:#f00}</style><div></div>");
        let laid = plain.lay_out(small(), None).expect("layout");
        assert_eq!(laid.sheets, [(225.0, 150.0); 5]);
        assert!(!laid.decides_size && !laid.decides_orientation && !laid.decides_margins);
        let page = whole(&plain, 0);
        assert_eq!((page.width, page.height), (300, 200));
        assert_eq!(dot(&page, 39, 100), [255, 255, 255]);
        assert_eq!(dot(&page, 41, 41), [255, 0, 0]);
        let half = PrintOptions {
            scale: 0.5,
            ..small()
        };
        assert_eq!(plain.lay_out(half, None).expect("layout").sheets.len(), 3);
        assert_eq!(dot(&whole(&plain, 0), 41, 159), [255, 0, 0]);

        let mut own = job(
            "<style>*{margin:0}@page{size:landscape;margin-top:60px}div{height:50px;background:#f00}</style><div></div>",
        );
        let upright = PrintOptions {
            paper_width_pt: 150.0,
            paper_height_pt: 225.0,
            ..small()
        };
        let laid = own.lay_out(upright, None).expect("layout");
        assert_eq!(laid.sheets, [(225.0, 150.0)]);
        assert!(laid.decides_orientation && !laid.decides_size && !laid.decides_margins);
        let page = whole(&own, 0);
        assert_eq!(dot(&page, 41, 58), [255, 255, 255]);
        assert_eq!(dot(&page, 41, 62), [255, 0, 0]);
        let mut all = job("<style>@page{size:100mm 50mm;margin:5mm}</style>");
        let laid = all.lay_out(small(), None).expect("layout");
        assert!(laid.decides_size && laid.decides_margins);
        assert!((laid.sheets[0].0 - 283.46).abs() < 0.1, "{laid:?}");
    }

    #[test]
    fn a_page_wider_than_the_paper_is_made_to_fit() {
        let mut wide = job(
            "<style>*{margin:0}div{width:880px;height:40px;background:linear-gradient(90deg,#f00 50%,#00f 50%)}</style><div></div>",
        );
        let fit = PrintOptions {
            fit: true,
            ..small()
        };
        let laid = wide.lay_out(fit, None).expect("layout");
        assert!((laid.scale - 0.25).abs() < 0.01, "{}", laid.scale);
        let page = whole(&wide, 0);
        assert_eq!(dot(&page, 42, 44), [255, 0, 0]);
        assert_eq!(dot(&page, 256, 44), [0, 0, 255]);
        assert_eq!(wide.lay_out(small(), None).expect("layout").scale, 1.0);
    }

    #[test]
    fn rows_painted_apart_are_the_page_painted_whole() {
        let mut page = job(
            "<style>*{margin:0}div{margin:3.3px;border:1px solid #333;border-radius:7px;box-shadow:0 2px 5px #888}</style>
             <div>some words</div><div style='transform:rotate(4deg)'>turned</div><div>more</div>",
        );
        page.lay_out(small(), Some("today".into())).expect("layout");
        let all = page.paint(0, 192.0, 0..u32::MAX).expect("whole");
        let mut rows = Vec::new();
        for start in (0..all.height).step_by(64) {
            rows.extend(page.paint(0, 192.0, start..start + 64).expect("rows").rgba);
        }
        assert_eq!(rows.len(), all.rgba.len());
        let apart = rows
            .iter()
            .zip(&all.rgba)
            .filter(|(a, b)| a.abs_diff(**b) > 40);
        assert!(apart.count() < 400);
        assert!(page.paint(1, 96.0, 0..1).is_err() && page.paint(0, 96.0, 500..600).is_err());
    }

    #[test]
    fn backgrounds_are_left_out_unless_the_page_insists() {
        let html = "<style>*{margin:0}div{height:30px;font:900 30px/30px sans-serif;color:#fff;background:#00f}
            .exact{-webkit-print-color-adjust:exact;print-color-adjust:exact}</style>
            <div>MMMM</div><div class=exact>MMMM</div><section class=exact><template
            shadowrootmode=open><p style='margin:0;height:30px;background:#0f0'></template></section>";
        let mut page = job(html);
        page.lay_out(small(), None).expect("layout");
        assert_eq!(dot(&whole(&page, 0), 250, 50), [0, 0, 255]);
        let plain = PrintOptions {
            print_background: false,
            ..small()
        };
        page.lay_out(plain, None).expect("layout");
        let shown = whole(&page, 0);
        assert_eq!(dot(&shown, 250, 50), [255, 255, 255]);
        assert_eq!(dot(&shown, 250, 85), [0, 0, 255]);
        assert_eq!(dot(&shown, 250, 115), [0, 255, 0], "in a shadow tree");
        // white words without their background are dark
        assert!(ink(&shown, 40..70) > 300);
        let gray = PrintOptions {
            grayscale: true,
            ..small()
        };
        page.lay_out(gray, None).expect("layout");
        assert_eq!(dot(&whole(&page, 0), 250, 50), [29, 29, 29]);
    }

    #[test]
    fn headers_stand_in_margins_that_have_room_for_them() {
        let html = "<title>A title</title><style>*{margin:0}</style><p>words";
        let mut page = job(html);
        page.lay_out(small(), None).expect("layout");
        let without = whole(&page, 0);
        assert_eq!((ink(&without, 0..38), ink(&without, 162..200)), (0, 0));
        page.lay_out(small(), Some("1/2/2027".into()))
            .expect("layout");
        let with = whole(&page, 0);
        assert!(ink(&with, 0..38) > 20 && ink(&with, 162..200) > 20);
        let narrow = PrintOptions {
            margins_pt: [10.0; 4],
            ..small()
        };
        page.lay_out(narrow, Some("1/2/2027".into()))
            .expect("layout");
        assert_eq!(ink(&whole(&page, 0), 0..12), 0);
    }

    #[test]
    fn a_picture_prints_at_its_own_size_and_what_is_selected_prints_alone() {
        let red = crate::png_from_rgba(40, 30, &[255, 0, 0, 255].repeat(1200));
        let html = format!(
            "<style>*{{margin:0}}img{{display:block}}</style><img src='data:image/png;base64,{}'>
             <p id=a>first words</p><p id=b>second words</p><p id=c>third</p>",
            crate::script::base64(&red)
        );
        let (mut browser, kept) = open(&html);
        browser
            .evaluate_script(
                "const range = document.createRange();
                 range.setStart(a.firstChild, 6); range.setEnd(b.firstChild, 6);
                 getSelection().addRange(range); print()",
            )
            .expect("print");
        let mut page = kept.0.borrow_mut().pop().expect("a job");
        assert!(page.has_selection());
        page.lay_out(small(), None).expect("layout");
        let all = whole(&page, 0);
        assert_eq!(dot(&all, 41, 41), [255, 0, 0]);
        assert_eq!(dot(&all, 79, 69), [255, 0, 0]);
        assert_eq!(dot(&all, 81, 41), [255, 255, 255]);
        let selected = PrintOptions {
            selection_only: true,
            ..small()
        };
        page.lay_out(selected, None).expect("layout");
        let part = only_selected(&page.source.document, &page.source.selection);
        let body = part.body_of(part.root()).expect("body");
        assert_eq!(
            part.element_text_content(body).as_deref(),
            Some("wordssecond")
        );
        assert_eq!(dot(&whole(&page, 0), 79, 41), [255, 255, 255]);
    }

    #[test]
    fn a_page_prints_as_it_stands_and_hears_of_it() {
        let (mut browser, kept) = open(
            "<title>was</title><p>page</p><script>
             print(); console.log('asked early');
             const media = matchMedia('print');
             media.onchange = event => console.log('media', event.matches, media.matches);
             onbeforeprint = () => { console.log('before', media.matches); document.title = 'for paper' };
             onafterprint = () => { console.log('after', media.matches); document.title = 'was' };
             onload = () => console.log('load');</script>",
        );
        let logs = |browser: &mut Browser| {
            let logs = browser.take_console_logs().into_iter();
            logs.map(|(_, text)| text).collect::<Vec<_>>()
        };
        let printed = [
            "before false",
            "media true true",
            "media false false",
            "after false",
        ];
        let expected = [&["asked early", "load"][..], &printed].concat();
        assert_eq!(logs(&mut browser), expected);
        browser.print().expect("print");
        assert_eq!(logs(&mut browser), printed);
        let titles = Vec::from_iter(kept.0.borrow().iter().map(PrintJob::title));
        assert_eq!(titles, ["for paper"; 2]);
        assert_eq!(browser.title().as_deref(), Some("was"));
    }

    #[test]
    fn a_frame_prints_its_own_document() {
        let (mut browser, kept) = open(
            "<title>outer</title><p>outer</p><iframe style='position:absolute;left:-9999px'></iframe>",
        );
        browser
            .evaluate_script(
                "const inner = document.querySelector('iframe').contentWindow;
                 inner.document.write('<title>bill</title><style>*{margin:0}p{height:200px;background:#0f0}</style><p>inner');
                 inner.document.close();
                 onbeforeprint = () => console.log('outer hears');
                 inner.onafterprint = () => console.log('inner hears');
                 inner.print()",
            )
            .expect("print");
        let mut page = kept.0.borrow_mut().pop().expect("a job");
        assert_eq!(page.title(), "bill");
        assert_eq!(page.lay_out(small(), None).expect("layout").sheets.len(), 2);
        assert_eq!(dot(&whole(&page, 1), 41, 60), [0, 255, 0]);
        let logs = browser.take_console_logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].1, "inner hears");
    }
}
