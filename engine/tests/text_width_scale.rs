use ceri_engine::{
    APP_ORIGIN, Browser, EngineHost, FontFace, FontSet, InputEvent, ResourceBundle, Size,
};
use std::rc::Rc;

const A: &[u8] = include_bytes!("fixtures/fonts/ceri-test.ttf");
const B: &[u8] = include_bytes!("fixtures/fonts/ceri-features.ttf");
fn page(scale: f32, face: &str) -> EngineHost {
    let repeated = "AVA A ".repeat(120);
    let markup = format!(
        "<style id='faces'>@font-face{{font-family:Probe;src:url('/{face}.ttf')}}</style><style>body{{margin:0}}.nowrap{{white-space:nowrap;display:inline-block;font:13.137px Probe,sans-serif;background:#dfecef}}#space{{letter-spacing:.071px}}#wrap{{width:200px;font:13.137px Probe,sans-serif}}</style><div class='nowrap' id='a'>{repeated}</div><div class='nowrap' id='space'>{repeated}</div><div id='wrap'>{repeated}</div>"
    );
    let mut res = ResourceBundle::default();
    res.insert("/index.html", "text/html", markup.as_bytes().to_vec())
        .unwrap();
    res.insert("/a.ttf", "font/ttf", A.to_vec()).unwrap();
    res.insert("/b.ttf", "font/ttf", B.to_vec()).unwrap();
    let fonts = Rc::new(FontSet::new(
        Rc::new(FontFace::parse(A.to_vec()).unwrap()),
        None,
    ));
    let browser = Browser::new(res).with_fonts(fonts);
    let mut host = EngineHost::with_scale(
        browser,
        Size {
            width: 800.,
            height: 520.,
        },
        scale,
    );
    host.navigate(&format!("{APP_ORIGIN}/index.html")).unwrap();
    host
}

fn snapshot(host: &mut EngineHost) -> (String, Vec<u8>) {
    let geometry=host.evaluate("['a','space','wrap'].map(id=>{let b=document.getElementById(id).getBoundingClientRect();return [b.width,b.height].join(',')}).join('|')").unwrap();
    let frame = host.render().unwrap().expect("frame");
    assert!(frame.canvas.non_background_pixels() > 0);
    (geometry, frame.canvas.rgba_pixels().to_vec())
}

#[test]
fn text_widths_after_a_scale_change_agree_with_a_fresh_font_set() {
    // All kept snapshots must precede the fresh ones; switching FontSet identities
    // between changes would hide the stale same-FontSet width cache.
    let scales = [1.0, 1.25, 1.5, 2.0, 1.0];
    let mut kept = page(scales[0], "a");
    let values = scales
        .into_iter()
        .enumerate()
        .map(|(i, scale)| {
            if i != 0 {
                kept.input(InputEvent::ScaleChanged(scale)).unwrap();
            }
            snapshot(&mut kept)
        })
        .collect::<Vec<_>>();
    for (scale, (geometry, pixels)) in scales.into_iter().zip(values) {
        let mut fresh = page(scale, "a");
        let (expected, expected_pixels) = snapshot(&mut fresh);
        assert_eq!(geometry, expected, "scale {scale}");
        assert!(
            pixels == expected_pixels,
            "full RGBA output at scale {scale}"
        );
    }
}

#[test]
fn the_text_width_cache_still_follows_a_web_face_revision_after_rescaling() {
    let (a_geometry, a_pixels) = snapshot(&mut page(1.25, "a"));
    let (b_geometry, b_pixels) = snapshot(&mut page(1.25, "b"));
    assert!(
        a_geometry != b_geometry || a_pixels != b_pixels,
        "the two local web-font fixtures must have observably different output"
    );

    let mut host = page(1.0, "a");
    let _ = snapshot(&mut host);
    host.input(InputEvent::ScaleChanged(1.25)).unwrap();
    let _ = snapshot(&mut host);
    // Keep the installed FontSet identity; change its registered web @font-face bytes.
    host.evaluate(r#"document.getElementById('faces').textContent="@font-face{font-family:Probe;src:url('/b.ttf')}" "#).unwrap();
    let (geometry, pixels) = snapshot(&mut host);
    let mut fresh = page(1.25, "b");
    let (expected, expected_pixels) = snapshot(&mut fresh);
    assert_eq!(geometry, expected);
    assert!(
        pixels == expected_pixels,
        "full RGBA output after web-font revision"
    );
}
